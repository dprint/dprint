use crate::environment::Environment;
use crate::plugins::FormatConfig;
use crate::plugins::InitializedPluginFormatRequest;
use crate::utils::AsyncMutex;
use crate::utils::LogLevel;
use dprint_core::configuration::ConfigurationDiagnostic;
use dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatConfigId;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::process::ProcessPluginCommunicator;
use dprint_core::plugins::process::ProcessPluginCommunicatorFormatRequest;
use dprint_core::plugins::process::ProcessPluginCommunicatorOptions;
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use super::ProcessPluginCommand;

struct ProcessRestartInfo<TEnvironment: Environment> {
  environment: TEnvironment,
  plugin_name: String,
  command: ProcessPluginCommand,
}

struct InnerState {
  registered_configs: RefCell<HashSet<FormatConfigId>>,
  communicator: Rc<ProcessPluginCommunicator>,
}

pub struct InitializedProcessPluginCommunicator<TEnvironment: Environment> {
  inner: AsyncMutex<InnerState>,
  restart_info: ProcessRestartInfo<TEnvironment>,
  is_shutdown: Cell<bool>,
}

impl<TEnvironment: Environment> InitializedProcessPluginCommunicator<TEnvironment> {
  pub async fn new(plugin_name: String, command: ProcessPluginCommand, environment: TEnvironment) -> Result<Self, FormatError> {
    let restart_info = ProcessRestartInfo {
      environment,
      plugin_name,
      command,
    };
    let communicator = create_new_communicator(&restart_info).await?;
    let initialized_communicator = Self {
      inner: AsyncMutex::new(InnerState {
        registered_configs: Default::default(),
        communicator: Rc::new(communicator),
      }),
      restart_info,
      is_shutdown: Cell::new(false),
    };

    Ok(initialized_communicator)
  }

  #[cfg(test)]
  pub async fn new_test_plugin_communicator(environment: TEnvironment) -> Self {
    use crate::plugins::implementations::process::get_test_safe_executable_path;
    use sys_traits::FsDirEntry;
    use sys_traits::FsReadDir;

    // find the test process plugin's extracted executable in the flat cache
    // layout (plugins/<hash>/test-process-plugin[.exe]); get_test_safe_executable_path
    // needs a real in-memory file to copy out and launch.
    let exe_name = if cfg!(windows) { "test-process-plugin.exe" } else { "test-process-plugin" };
    let plugins_dir = environment.get_cache_dir().join("plugins");
    let plugin_file_path = environment
      .fs_read_dir(&plugins_dir)
      .unwrap()
      .map(|entry| entry.unwrap().path().join(exe_name))
      .find(|path| environment.path_exists(path))
      .expect("expected the test process plugin to be set up in the cache");
    // the builder sets up the default (0.1.0) test process plugin
    let test_plugin_file_path = get_test_safe_executable_path("0.1.0", plugin_file_path, &environment);

    Self::new(
      "test-process-plugin".to_string(),
      ProcessPluginCommand::executable(test_plugin_file_path),
      environment.clone(),
    )
    .await
    .unwrap()
  }

  pub async fn shutdown(&self) {
    self.is_shutdown.set(true);
    self.get_inner().await.shutdown().await
  }

  pub async fn get_license_text(&self) -> Result<String, FormatError> {
    self.get_inner().await.license_text().await
  }

  pub async fn get_resolved_config(&self, config: &FormatConfig) -> Result<String, FormatError> {
    self.get_inner_ensure_config(config).await?.resolved_config(config.id).await
  }

  pub async fn get_file_matching_info(&self, config: &FormatConfig) -> Result<FileMatchingInfo, FormatError> {
    self.get_inner_ensure_config(config).await?.file_matching_info(config.id).await
  }

  pub async fn get_config_diagnostics(&self, config: &FormatConfig) -> Result<Vec<ConfigurationDiagnostic>, FormatError> {
    self.get_inner_ensure_config(config).await?.config_diagnostics(config.id).await
  }

  pub async fn check_config_updates(&self, message: &CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, FormatError> {
    self.get_inner().await.check_config_updates(message).await
  }

  pub async fn format_text(&self, request: InitializedPluginFormatRequest) -> FormatResult {
    match self
      .get_inner_ensure_config(&request.config)
      .await?
      .format_text(ProcessPluginCommunicatorFormatRequest {
        file_path: request.file_path,
        file_bytes: request.file_text,
        range: request.range,
        config_id: request.config.id,
        override_config: request.override_config,
        on_host_format: request.on_host_format,
        token: request.token,
      })
      .await
    {
      Ok(result) => Ok(result),
      Err(err) => {
        // attempt to restart the communicator if this fails and it's no longer alive
        let mut inner = self.inner.lock().await;
        self.restart_if_not_alive(&mut inner).await?;
        Err(err)
      }
    }
  }

  pub async fn get_inner(&self) -> Rc<ProcessPluginCommunicator> {
    self.inner.lock().await.communicator.clone()
  }

  pub async fn get_inner_ensure_config(&self, config: &FormatConfig) -> Result<Rc<ProcessPluginCommunicator>, FormatError> {
    let mut inner = self.inner.lock().await;
    let has_config = inner.registered_configs.borrow_mut().contains(&config.id);
    if !has_config {
      if let Err(err) = inner.communicator.register_config(config.id, &config.global, &config.plugin).await {
        // the process may have stopped since it was last used (ex. it crashed), so
        // restart it and try again rather than failing for this config forever
        if !self.restart_if_not_alive(&mut inner).await? {
          return Err(err);
        }
        inner.communicator.register_config(config.id, &config.global, &config.plugin).await?;
      }
      inner.registered_configs.borrow_mut().insert(config.id);
    }
    Ok(inner.communicator.clone())
  }

  /// Restarts the process when it's no longer alive, returning whether it was restarted.
  async fn restart_if_not_alive(&self, inner: &mut InnerState) -> Result<bool, FormatError> {
    // don't restart when the failure was caused by shutting down
    if self.is_shutdown.get() || inner.communicator.is_process_alive().await {
      return Ok(false);
    }
    *inner = InnerState {
      registered_configs: Default::default(),
      communicator: Rc::new(create_new_communicator(&self.restart_info).await?),
    };
    Ok(true)
  }
}

async fn create_new_communicator<TEnvironment: Environment>(restart_info: &ProcessRestartInfo<TEnvironment>) -> Result<ProcessPluginCommunicator, FormatError> {
  // ensure it's initialized each time
  let plugin_name = restart_info.plugin_name.to_string();
  let environment = restart_info.environment.clone();
  let command = &restart_info.command;
  let communicator = ProcessPluginCommunicator::new_with_args(ProcessPluginCommunicatorOptions {
    executable_file_path: &command.executable_file_path,
    args: &command.args,
    current_dir: command.current_dir.as_deref(),
    is_init: false,
    on_std_err: move |error_message| {
      // consider messages from process plugins as warnings
      if environment.log_level().is_warn() {
        environment.log_stderr_with_context(LogLevel::Warn, &error_message, &plugin_name);
      }
    },
  })
  .await?;
  Ok(communicator)
}

#[cfg(test)]
mod test {
  use std::path::PathBuf;
  use std::rc::Rc;
  use std::sync::Arc;
  use std::time::Duration;

  use dprint_core::async_runtime::FutureExt;
  use dprint_core::async_runtime::future;
  use dprint_core::configuration::ConfigKeyMap;
  use dprint_core::plugins::NullCancellationToken;
  use tokio_util::sync::CancellationToken;

  use super::*;
  use crate::environment::TestEnvironmentBuilder;

  #[test]
  fn should_handle_killing_process_plugin() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        // ensure that the config gets recreated as well
        let communicator = Rc::new(InitializedProcessPluginCommunicator::new_test_plugin_communicator(environment.clone()).await);
        let format_config = Arc::new(FormatConfig {
          id: FormatConfigId::from_raw(1),
          plugin: {
            let mut config = ConfigKeyMap::new();
            config.insert("ending".to_string(), "custom".to_string().into());
            config
          },
          global: Default::default(),
        });

        // ensure basic formatting works
        {
          let formatted_text = communicator
            .format_text(InitializedPluginFormatRequest {
              file_path: PathBuf::from("test.txt"),
              file_text: Arc::new("testing".to_string().into_bytes()),
              range: None,
              config: format_config.clone(),
              override_config: Default::default(),
              on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
              token: Arc::new(NullCancellationToken),
            })
            .await
            .unwrap();
          assert_eq!(formatted_text.map(|t| String::from_utf8(t).unwrap()), Some("testing_custom".to_string()));
        }

        // now start up a few formats that will never finish
        let mut futures = Vec::with_capacity(10);
        for _ in 0..10 {
          let communicator = communicator.clone();
          let format_config = format_config.clone();
          futures.push(dprint_core::async_runtime::spawn(async move {
            communicator
              .format_text(InitializedPluginFormatRequest {
                file_path: PathBuf::from("test.txt"),
                // special text that makes it wait for cancellation
                file_text: Arc::new("wait_cancellation".to_string().into_bytes()),
                range: None,
                config: format_config,
                override_config: Default::default(),
                on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
                token: Arc::new(NullCancellationToken),
              })
              .await
          }));
        }

        // spawn a task to kill the process plugin after a bit of time
        let inner_communicator = communicator.get_inner().await;
        dprint_core::async_runtime::spawn(async move {
          // give everything some time to queue up then kill the process
          tokio::time::sleep(Duration::from_millis(100)).await;
          inner_communicator.kill();
        });

        // get all the results and they should be error messages
        let results = future::join_all(futures).await;
        for result in results {
          let err_text = result.unwrap().err().unwrap().to_string();
          assert!(err_text.contains("Error waiting on message"), "{}", err_text);
          assert!(err_text.contains("channel closed"), "{}", err_text);
        }

        // ensure we can still format with the original config
        {
          let formatted_text = communicator
            .format_text(InitializedPluginFormatRequest {
              file_path: PathBuf::from("test.txt"),
              file_text: Arc::new("testing".to_string().into_bytes()),
              range: None,
              config: format_config.clone(),
              override_config: Default::default(),
              on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
              token: Arc::new(NullCancellationToken),
            })
            .await
            .unwrap();
          assert_eq!(formatted_text.map(|t| String::from_utf8(t).unwrap()), Some("testing_custom".to_string()));
        }

        assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());

        communicator.shutdown().await;
      }
    })
  }

  #[test]
  fn should_restart_killed_process_plugin_when_registering_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let communicator = InitializedProcessPluginCommunicator::new_test_plugin_communicator(environment.clone()).await;
        let format = |id: u32| {
          communicator.format_text(InitializedPluginFormatRequest {
            file_path: PathBuf::from("test.txt"),
            file_text: Arc::new("testing".to_string().into_bytes()),
            range: None,
            config: Arc::new(FormatConfig {
              id: FormatConfigId::from_raw(id),
              plugin: Default::default(),
              global: Default::default(),
            }),
            override_config: Default::default(),
            on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
            token: Arc::new(NullCancellationToken),
          })
        };
        assert!(format(1).await.unwrap().is_some());

        // kill it while it's not doing anything, then format with a config
        // that hasn't been registered yet (ex. after the config changed)
        communicator.get_inner().await.kill();
        assert!(format(2).await.unwrap().is_some());

        communicator.shutdown().await;
      }
    })
  }

  #[test]
  fn should_handle_cancellation() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let communicator = InitializedProcessPluginCommunicator::new_test_plugin_communicator(environment.clone()).await;
        let format_config = Arc::new(FormatConfig {
          id: FormatConfigId::from_raw(1),
          plugin: Default::default(),
          global: Default::default(),
        });

        // start up a format that will wait for cancellation
        let token = Arc::new(CancellationToken::new());
        let future = communicator.format_text(InitializedPluginFormatRequest {
          file_path: PathBuf::from("test.txt"),
          // special text that makes it wait for cancellation
          file_text: Arc::new("wait_cancellation".to_string().into_bytes()),
          config: format_config.clone(),
          range: None,
          override_config: Default::default(),
          on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
          token: token.clone(),
        });

        // spawn a task to wait a bit and then cancel the token
        dprint_core::async_runtime::spawn(async move {
          // give everything some time to queue up
          tokio::time::sleep(Duration::from_millis(100)).await;
          token.cancel();
        });

        // drive the future forward in the meantime and get the result
        let result = future.await;

        // should return Ok(None)
        assert_eq!(result.unwrap(), None);

        communicator.shutdown().await;
      }
    })
  }

  #[test]
  fn should_not_restart_process_plugin_after_shutdown() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin().build();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let test_environment = environment.clone();
    // run on another thread so a hang fails the test instead of blocking it forever
    let handle = std::thread::spawn(move || {
      test_environment.run_in_runtime({
        let environment = test_environment.clone();
        async move {
          let communicator = Rc::new(InitializedProcessPluginCommunicator::new_test_plugin_communicator(environment.clone()).await);
          let format_config = Arc::new(FormatConfig {
            id: FormatConfigId::from_raw(1),
            plugin: Default::default(),
            global: Default::default(),
          });

          // start up a format that will never finish
          let handle = dprint_core::async_runtime::spawn({
            let communicator = communicator.clone();
            async move {
              communicator
                .format_text(InitializedPluginFormatRequest {
                  file_path: PathBuf::from("test.txt"),
                  // special text that makes it wait for cancellation
                  file_text: Arc::new("wait_cancellation".to_string().into_bytes()),
                  range: None,
                  config: format_config,
                  override_config: Default::default(),
                  on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
                  token: Arc::new(NullCancellationToken),
                })
                .await
            }
          });

          // give it some time to start then shut down while it's in flight
          tokio::time::sleep(Duration::from_millis(100)).await;
          let inner_communicator = communicator.get_inner().await;
          communicator.shutdown().await;

          // the in-flight format should error without starting a new process
          assert!(handle.await.unwrap().is_err());
          assert!(Rc::ptr_eq(&inner_communicator, &communicator.get_inner().await));
        }
      });
      tx.send(()).unwrap();
    });
    let completed = rx.recv_timeout(std::time::Duration::from_secs(10));
    // a disconnect means the thread panicked, which joining it reports
    assert!(
      !matches!(completed, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
      "hung shutting down a process plugin with a format in flight"
    );
    handle.join().unwrap();
  }

  #[test]
  fn should_not_hang_when_plugin_subprocess_holds_stdio_open() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin().build();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let test_environment = environment.clone();
    let handle = std::thread::spawn(move || {
      test_environment.run_in_runtime({
        let environment = test_environment.clone();
        async move {
          let communicator = Rc::new(InitializedProcessPluginCommunicator::new_test_plugin_communicator(environment.clone()).await);
          let format_config = Arc::new(FormatConfig {
            id: FormatConfigId::from_raw(1),
            plugin: Default::default(),
            global: Default::default(),
          });

          let formatted_text = communicator
            .format_text(InitializedPluginFormatRequest {
              file_path: PathBuf::from("test.txt"),
              // special text that makes the plugin spawn a subprocess that holds its stdio pipes open
              file_text: Arc::new("spawn_pipe_holder".to_string().into_bytes()),
              range: None,
              config: format_config.clone(),
              override_config: Default::default(),
              on_host_format: Rc::new(|_| future::ready(Ok(None)).boxed_local()),
              token: Arc::new(NullCancellationToken),
            })
            .await
            .unwrap();
          assert_eq!(
            formatted_text.map(|t| String::from_utf8(t).unwrap()),
            Some("spawn_pipe_holder_formatted_process".to_string())
          );

          communicator.shutdown().await;
        }
      });
      tx.send(()).unwrap();
    });
    let completed = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert!(
      completed.is_ok(),
      "hung shutting down a process plugin whose spawned subprocess holds the stdio pipes open"
    );
    handle.join().unwrap();
  }
}
