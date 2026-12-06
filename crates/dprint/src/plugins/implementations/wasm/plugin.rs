use dprint_core::async_runtime::FutureExt;
use dprint_core::async_runtime::LocalBoxFuture;
use dprint_core::async_runtime::async_trait;
use dprint_core::plugins::CancellationToken;
use dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::CriticalFormatError;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatRange;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::process::HostFormatCallback;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use dprint_core::configuration::ConfigKeyMap;
use dprint_core::configuration::ConfigurationDiagnostic;

use super::InitializedWasmPluginInstance;
use super::WasmError;
use super::WasmHostFormatSender;
use super::WasmStackOverflowError;
use super::create_pools_import_object;
use super::instance::Store;
use super::load_instance;
use super::load_instance::WasmInstance;
use super::load_instance::WasmModule;
use super::load_instance::plugin_initializes_on_start;
use super::thread_stack::record_thread_stack_start;
use crate::environment::Environment;
use crate::plugins::FormatConfig;
use crate::plugins::FormatThreadJob;
use crate::plugins::FormatThreadRequest;
use crate::plugins::InitializedPlugin;
use crate::plugins::InitializedPluginFormatRequest;
use crate::plugins::Plugin;
use crate::plugins::ReceivedPluginInfo;
use crate::plugins::ThreadHostFormat;
use crate::plugins::implementations::wasm::create_wasm_plugin_instance;

/// Creates instances of a Wasm plugin, which may be done on any thread.
pub struct ThreadWasmPlugin {
  module: WasmModule,
  load_instance: Arc<LoadInstanceFn>,
}

impl ThreadWasmPlugin {
  pub(super) fn create_instance(&self, host_format_sender: WasmHostFormatSender) -> Result<Box<dyn InitializedWasmPluginInstance>, WasmError> {
    let (store, instance) = (self.load_instance)(&self.module, host_format_sender)?;
    create_wasm_plugin_instance(store, instance)
  }
}

pub struct WasmPlugin<TEnvironment: Environment> {
  thread_plugin: Arc<ThreadWasmPlugin>,
  environment: TEnvironment,
  plugin_info: ReceivedPluginInfo,
}

impl<TEnvironment: Environment> WasmPlugin<TEnvironment> {
  pub fn new(module: WasmModule, plugin_info: ReceivedPluginInfo, environment: TEnvironment) -> Self {
    let initializes_on_start = plugin_initializes_on_start(&plugin_info);
    if initializes_on_start {
      log_warn!(
        environment,
        "WARNING: {} {} will break in a future version of dprint due to an incompatibility. Please upgrade to version 0.0.19 or later.",
        plugin_info.name,
        plugin_info.version,
      );
    }
    let module = module.with_initializes_on_start(initializes_on_start);
    let load_instance: Arc<LoadInstanceFn> = Arc::new({
      let environment = environment.clone();
      let plugin_name = plugin_info.name.clone();
      move |module: &WasmModule, host_format_sender| {
        let (linker, host_state) = create_pools_import_object(environment.clone(), &plugin_name, module.version(), module.engine(), host_format_sender)?;
        let mut store = module.new_store(host_state);
        let instance = load_instance(&mut store, module, linker)?;
        Ok((store, instance))
      }
    });
    WasmPlugin {
      thread_plugin: Arc::new(ThreadWasmPlugin { module, load_instance }),
      environment,
      plugin_info,
    }
  }
}

#[async_trait(?Send)]
impl<TEnvironment: Environment> Plugin for WasmPlugin<TEnvironment> {
  fn info(&self) -> &ReceivedPluginInfo {
    &self.plugin_info
  }

  fn is_process_plugin(&self) -> bool {
    false
  }

  fn thread_plugin(&self) -> Option<Arc<ThreadWasmPlugin>> {
    Some(self.thread_plugin.clone())
  }

  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>, FormatError> {
    let plugin: Rc<dyn InitializedPlugin> = Rc::new(InitializedWasmPlugin::new(
      self.info().name.clone(),
      self.thread_plugin.clone(),
      self.environment.clone(),
    ));

    Ok(plugin)
  }
}

struct WasmPluginFormatMessage {
  file_path: PathBuf,
  file_bytes: Arc<Vec<u8>>,
  range: FormatRange,
  config: Arc<FormatConfig>,
  override_config: ConfigKeyMap,
  token: Arc<dyn CancellationToken>,
}

/// A `FormatThreadRequest` without what has to stay on the runtime's thread.
struct WasmPluginJobMessage {
  config: Arc<FormatConfig>,
  token: Arc<dyn CancellationToken>,
  thread_host_format: Option<Arc<dyn ThreadHostFormat>>,
  job: FormatThreadJob,
}

type WasmResponseSender<T> = tokio::sync::oneshot::Sender<T>;

enum WasmPluginMessage {
  LicenseText(WasmResponseSender<Result<String, WasmError>>),
  ResolvedConfig(Arc<FormatConfig>, WasmResponseSender<Result<String, WasmError>>),
  CheckConfigUpdates(Arc<CheckConfigUpdatesMessage>, WasmResponseSender<Result<Vec<ConfigChange>, WasmError>>),
  FileMatchingInfo(Arc<FormatConfig>, WasmResponseSender<Result<FileMatchingInfo, WasmError>>),
  ConfigDiagnostics(Arc<FormatConfig>, WasmResponseSender<Result<Vec<ConfigurationDiagnostic>, WasmError>>),
  FormatRequest(Arc<WasmPluginFormatMessage>, WasmResponseSender<FormatResult>),
  RunJob(Arc<WasmPluginJobMessage>, WasmResponseSender<Result<(), FormatError>>),
}

type WasmPluginSender = std::sync::mpsc::Sender<WasmPluginMessage>;

#[derive(Clone)]
struct InstanceState {
  host_format_callback: HostFormatCallback,
}

struct WasmPluginSenderWithState {
  sender: Rc<WasmPluginSender>,
  instance_state_cell: Rc<RefCell<Option<InstanceState>>>,
}

type LoadInstanceFn = dyn Fn(&WasmModule, WasmHostFormatSender) -> Result<(Store, WasmInstance), WasmError> + Send + Sync;

pub struct InitializedWasmPlugin<TEnvironment: Environment> {
  name: String,
  pending_instances: RefCell<Vec<WasmPluginSenderWithState>>,
  thread_plugin: Arc<ThreadWasmPlugin>,
  environment: TEnvironment,
}

impl<TEnvironment: Environment> Drop for InitializedWasmPlugin<TEnvironment> {
  fn drop(&mut self) {
    let start = Instant::now();
    let len = {
      let instances = {
        let mut instances = self.pending_instances.borrow_mut();
        std::mem::take(&mut *instances)
      };

      instances.len()
    };
    log_debug!(
      self.environment,
      "Dropped {} ({} instances) in {}ms",
      self.name,
      len,
      start.elapsed().as_millis()
    );
  }
}

impl<TEnvironment: Environment> InitializedWasmPlugin<TEnvironment> {
  pub fn new(name: String, thread_plugin: Arc<ThreadWasmPlugin>, environment: TEnvironment) -> Self {
    Self {
      name,
      pending_instances: Default::default(),
      thread_plugin,
      environment,
    }
  }

  async fn with_instance<T>(
    &self,
    instance_state: Option<InstanceState>,
    action: impl Fn(Rc<WasmPluginSender>) -> LocalBoxFuture<'static, Result<T, FormatError>>,
  ) -> Result<T, FormatError> {
    let plugin = match self.get_or_create_instance(instance_state.clone()).await {
      Ok(instance) => instance,
      Err(err) => return Err(CriticalFormatError(err).into()),
    };
    let result = action(plugin.sender.clone()).await;
    match result {
      Ok(result) => {
        self.release_instance(plugin);
        Ok(result)
      }
      Err(original_err) if is_stack_overflow(&original_err) => {
        // the instance trapped, so it's dropped rather than released, and
        // formatting the file again would only run out of stack again
        Err(FormatError::new(format!(
          "{} ran out of stack, which happens when the code is nested too deeply.",
          self.name
        )))
      }
      Err(original_err) if original_err.downcast_ref::<CriticalFormatError>().is_some() => {
        let plugin = match self.get_or_create_instance(instance_state).await {
          Ok(plugin) => plugin,
          Err(err) => return Err(CriticalFormatError(err).into()),
        };

        // try again
        let result = action(plugin.sender.clone()).await;
        match result {
          Ok(result) => {
            self.release_instance(plugin);
            Ok(result)
          }
          Err(reinitialize_err) if reinitialize_err.downcast_ref::<CriticalFormatError>().is_some() => Err(
            CriticalFormatError(FormatError::new(format!(
              concat!(
                "Originally panicked in {}, then failed reinitialize. ",
                "This may be a bug in the plugin, the dprint cli is out of date, or the ",
                "plugin is out of date.\nOriginal error: {}\nReinitialize error: {}",
              ),
              self.name, original_err, reinitialize_err,
            )))
            .into(),
          ),
          Err(err) => {
            self.release_instance(plugin);
            Err(err)
          }
        }
      }
      Err(err) => {
        self.release_instance(plugin);
        Err(err)
      }
    }
  }

  async fn get_or_create_instance(&self, instance_state: Option<InstanceState>) -> Result<WasmPluginSenderWithState, FormatError> {
    let maybe_instance = self.pending_instances.borrow_mut().pop(); // needs to be on a separate line
    let plugin_sender = match maybe_instance {
      Some(instance) => instance,
      None => self.create_instance().await?,
    };
    *plugin_sender.instance_state_cell.borrow_mut() = instance_state;
    Ok(plugin_sender)
  }

  fn release_instance(&self, plugin_sender: WasmPluginSenderWithState) {
    *plugin_sender.instance_state_cell.borrow_mut() = None;
    self.pending_instances.borrow_mut().push(plugin_sender);
  }

  async fn create_instance(&self) -> Result<WasmPluginSenderWithState, FormatError> {
    let start_instant = Instant::now();
    log_debug!(self.environment, "Creating instance of {}", self.name);

    let (host_format_tx, mut host_format_rx) = tokio::sync::mpsc::unbounded_channel::<(HostFormatRequest, std::sync::mpsc::Sender<FormatResult>)>();
    let instance_state_cell: Rc<RefCell<Option<InstanceState>>> = Default::default();

    dprint_core::async_runtime::spawn({
      let instance_state_cell = instance_state_cell.clone();
      async move {
        while let Some((request, sender)) = host_format_rx.recv().await {
          let instance_state = instance_state_cell.borrow().clone();
          match instance_state {
            Some(instance_state) => {
              let message = (instance_state.host_format_callback)(request).await;
              if sender.send(message).is_err() {
                return; // disconnected
              }
            }
            None => {
              if sender.send(Err(FormatError::new("Host format callback was not set."))).is_err() {
                return; // disconnected
              }
            }
          }
        }
      }
    });

    let (tx, rx) = std::sync::mpsc::channel::<WasmPluginMessage>();
    let (initialize_tx, initialize_rx) = tokio::sync::oneshot::channel::<Result<(), WasmError>>();

    // spawn the wasm instance on a dedicated blocking thread to reduce issues.
    // the runtime gives its blocking threads a large stack (see
    // WASM_PLUGIN_THREAD_STACK_SIZE) so wasmtime can run wasm on this native
    // stack, up to MAX_WASM_STACK_SIZE.
    dprint_core::async_runtime::spawn_blocking({
      let thread_plugin = self.thread_plugin.clone();
      move || {
        record_thread_stack_start();
        let mut instance = match thread_plugin.create_instance(host_format_tx) {
          Ok(instance) => {
            if initialize_tx.send(Ok(())).is_err() {
              return; // disconnected
            }
            instance
          }
          Err(err) => {
            let _ = initialize_tx.send(Err(err));
            return; // quit
          }
        };
        while let Ok(message) = rx.recv() {
          match message {
            WasmPluginMessage::LicenseText(response) => {
              let result = instance.license_text();
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
            WasmPluginMessage::CheckConfigUpdates(message, response) => {
              let result = instance.check_config_updates(&message);
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
            WasmPluginMessage::ConfigDiagnostics(config, response) => {
              let result = instance.config_diagnostics(&config);
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
            WasmPluginMessage::FileMatchingInfo(config, response) => {
              let result = instance.file_matching_info(&config);
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
            WasmPluginMessage::ResolvedConfig(config, response) => {
              let result = instance.resolved_config(&config);
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
            WasmPluginMessage::FormatRequest(request, response) => {
              instance.set_thread_host_format(None);
              let result = instance.format_text(
                &request.file_path,
                &request.file_bytes,
                request.range.clone(),
                &request.config,
                &request.override_config,
                request.token.clone(),
              );
              // release the text before responding so the receiver can take
              // ownership of it without copying when nothing else holds it
              drop(request);
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
            WasmPluginMessage::RunJob(request, response) => {
              instance.set_thread_host_format(request.thread_host_format.clone());
              let result = (request.job)(&mut |file_path, file_bytes, override_config| {
                instance.format_text(file_path, file_bytes, None, &request.config, override_config, request.token.clone())
              });
              if response.send(result).is_err() {
                break; // disconnected
              }
            }
          }
        }
      }
    });

    // wait for initialization
    initialize_rx.await?.map_err(FormatError::new)?;

    log_debug!(
      self.environment,
      "Created instance of {} in {}ms",
      self.name,
      start_instant.elapsed().as_millis() as u64
    );
    Ok(WasmPluginSenderWithState {
      sender: Rc::new(tx),
      instance_state_cell,
    })
  }
}

#[async_trait(?Send)]
impl<TEnvironment: Environment> InitializedPlugin for InitializedWasmPlugin<TEnvironment> {
  async fn license_text(&self) -> Result<String, FormatError> {
    self
      .with_instance(None, move |plugin_sender| {
        async move { send_message(&plugin_sender, WasmPluginMessage::LicenseText).await?.map_err(FormatError::new) }.boxed_local()
      })
      .await
  }

  async fn resolved_config(&self, config: Arc<FormatConfig>) -> Result<String, FormatError> {
    self
      .with_instance(None, move |plugin_sender| {
        let config = config.clone();
        async move {
          send_message(&plugin_sender, |tx| WasmPluginMessage::ResolvedConfig(config, tx))
            .await?
            .map_err(FormatError::new)
        }
        .boxed_local()
      })
      .await
  }

  async fn file_matching_info(&self, config: Arc<FormatConfig>) -> Result<FileMatchingInfo, FormatError> {
    self
      .with_instance(None, move |plugin_sender| {
        let config = config.clone();
        async move {
          send_message(&plugin_sender, |tx| WasmPluginMessage::FileMatchingInfo(config, tx))
            .await?
            .map_err(FormatError::new)
        }
        .boxed_local()
      })
      .await
  }

  async fn config_diagnostics(&self, config: Arc<FormatConfig>) -> Result<Vec<ConfigurationDiagnostic>, FormatError> {
    self
      .with_instance(None, move |plugin_sender| {
        let config = config.clone();
        async move {
          send_message(&plugin_sender, |tx| WasmPluginMessage::ConfigDiagnostics(config, tx))
            .await?
            .map_err(FormatError::new)
        }
        .boxed_local()
      })
      .await
  }

  async fn check_config_updates(&self, message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, FormatError> {
    let message = Arc::new(message);
    self
      .with_instance(None, move |plugin_sender| {
        let message = message.clone();
        async move {
          send_message(&plugin_sender, |tx| WasmPluginMessage::CheckConfigUpdates(message, tx))
            .await?
            .map_err(FormatError::new)
        }
        .boxed_local()
      })
      .await
  }

  async fn format_text(&self, request: InitializedPluginFormatRequest) -> FormatResult {
    if request.token.is_cancelled() {
      return Ok(None);
    }
    let message = Arc::new(WasmPluginFormatMessage {
      file_path: request.file_path,
      file_bytes: request.file_text,
      range: request.range,
      config: request.config,
      override_config: request.override_config,
      token: request.token,
    });
    let instance_state = InstanceState {
      host_format_callback: request.on_host_format,
    };
    self
      .with_instance(Some(instance_state), move |plugin_sender| {
        let message = message.clone();
        async move { send_message(&plugin_sender, |tx| WasmPluginMessage::FormatRequest(message, tx)).await? }.boxed_local()
      })
      .await
  }

  fn has_format_thread(&self) -> bool {
    true
  }

  async fn run_on_format_thread(&self, request: FormatThreadRequest) -> Result<(), FormatError> {
    if request.token.is_cancelled() {
      return Ok(());
    }
    let message = Arc::new(WasmPluginJobMessage {
      config: request.config,
      token: request.token,
      thread_host_format: request.thread_host_format,
      job: request.job,
    });
    let instance_state = InstanceState {
      host_format_callback: request.on_host_format,
    };
    self
      .with_instance(Some(instance_state), move |plugin_sender| {
        let message = message.clone();
        async move { send_message(&plugin_sender, |tx| WasmPluginMessage::RunJob(message, tx)).await? }.boxed_local()
      })
      .await
  }

  async fn shutdown(&self) {
    // do nothing
  }
}

/// Sends a message to an instance's thread and waits for its response.
///
/// The thread only stops responding when it panicked (ex. in a host function), which
/// is a critical error so that the instance isn't used again.
async fn send_message<T>(plugin_sender: &WasmPluginSender, create_message: impl FnOnce(WasmResponseSender<T>) -> WasmPluginMessage) -> Result<T, FormatError> {
  let (tx, rx) = tokio::sync::oneshot::channel();
  plugin_sender
    .send(create_message(tx))
    .map_err(|err| CriticalFormatError(FormatError::new(err)))?;
  rx.await.map_err(|err| CriticalFormatError(FormatError::new(err)).into())
}

fn is_stack_overflow(err: &FormatError) -> bool {
  err
    .downcast_ref::<CriticalFormatError>()
    .is_some_and(|critical| critical.0.downcast_ref::<WasmStackOverflowError>().is_some())
}

#[cfg(test)]
mod test {
  use dprint_core::plugins::FormatConfigId;
  use dprint_core::plugins::NullCancellationToken;

  use super::*;
  use crate::arg_parser::CliArgs;
  use crate::configuration::resolve_config_from_args;
  use crate::environment::TestEnvironmentBuilder;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::utils::Downloader;

  #[test]
  fn should_not_reuse_instance_whose_thread_panicked() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
        let resolver = Rc::new(PluginResolver::new(environment.clone(), plugin_cache, Default::default()));
        let config = resolve_config_from_args(&CliArgs::empty(), &Downloader::for_testing(&environment))
          .await
          .unwrap();
        let plugins = resolver.resolve_plugins(config.plugins.clone()).await.unwrap();
        let instance = plugins[0].initialize().await.unwrap();
        let run_job = |job: FormatThreadJob| {
          instance.run_on_format_thread(FormatThreadRequest {
            config: Arc::new(FormatConfig {
              id: FormatConfigId::from_raw(1),
              global: Default::default(),
              plugin: Default::default(),
            }),
            on_host_format: Rc::new(|_| async { Ok(None) }.boxed_local()),
            thread_host_format: None,
            token: Arc::new(NullCancellationToken),
            job,
          })
        };

        // panicking on the instance's thread, which is like a host function panicking
        let err = run_job(Arc::new(|_| panic!("test panic"))).await.unwrap_err();
        assert!(err.downcast_ref::<CriticalFormatError>().is_some(), "{err:#}");
        // the instance that panicked isn't used again
        run_job(Arc::new(|_| Ok(()))).await.unwrap();
        resolver.clear_and_shutdown_initialized().await;
      }
    });
  }
}
