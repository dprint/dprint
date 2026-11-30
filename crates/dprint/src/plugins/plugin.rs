use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use dprint_core::async_runtime::async_trait;
use dprint_core::configuration::ConfigKeyMap;
use dprint_core::configuration::ConfigurationDiagnostic;
use dprint_core::configuration::GlobalConfiguration;
use dprint_core::plugins::CancellationToken;
use dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::CriticalFormatError;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatConfigId;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatRange;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::process::HostFormatCallback;

use crate::plugins::ReceivedPluginInfo;
use crate::plugins::ThreadWasmPlugin;

/// Looks for a [`CriticalFormatError`] in an `anyhow::Error`, whether it was
/// stored directly or wrapped in a [`FormatError`].
pub fn maybe_critical_format_error(err: &anyhow::Error) -> Option<&CriticalFormatError> {
  if let Some(critical) = err.downcast_ref::<CriticalFormatError>() {
    Some(critical)
  } else {
    err.downcast_ref::<FormatError>().and_then(|err| err.downcast_ref::<CriticalFormatError>())
  }
}

/// Converts an `anyhow::Error` into a [`FormatError`] while preserving a
/// possible [`CriticalFormatError`] so it can still be detected later.
pub fn anyhow_to_format_error(err: anyhow::Error) -> FormatError {
  match err.downcast::<FormatError>() {
    Ok(err) => err,
    Err(err) => match err.downcast::<CriticalFormatError>() {
      Ok(critical) => FormatError::from(critical),
      Err(err) => FormatError::new(err),
    },
  }
}

#[async_trait(?Send)]
pub trait Plugin: Send + Sync {
  fn info(&self) -> &ReceivedPluginInfo;

  /// Initializes the plugin.
  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>>;

  /// Gets if this is a process plugin.
  fn is_process_plugin(&self) -> bool;

  /// Gets what's necessary to create instances of the plugin on any thread, if
  /// the plugin supports that.
  fn thread_plugin(&self) -> Option<Arc<ThreadWasmPlugin>> {
    None
  }
}

pub struct FormatConfig {
  pub id: FormatConfigId,
  pub plugin: ConfigKeyMap,
  pub global: GlobalConfiguration,
}

pub struct InitializedPluginFormatRequest {
  pub file_path: PathBuf,
  pub file_text: Arc<Vec<u8>>,
  pub range: FormatRange,
  pub config: Arc<FormatConfig>,
  pub override_config: ConfigKeyMap,
  pub on_host_format: HostFormatCallback,
  pub token: Arc<dyn CancellationToken>,
}

/// Says how to do a host format on the thread of the plugin that requested it,
/// which saves going to the runtime's thread and another plugin thread and back.
pub trait ThreadHostFormat: Send + Sync {
  /// Gets what to format the text with in order, or `None` when the request
  /// needs to be done by calling `on_host_format` instead.
  fn resolve(&self, request: &HostFormatRequest) -> Option<Vec<ThreadFormat>>;
}

/// A format to do on the current thread.
pub struct ThreadFormat {
  pub plugin: Arc<ThreadWasmPlugin>,
  pub file_path: PathBuf,
  pub config: Arc<FormatConfig>,
  pub override_config: ConfigKeyMap,
}

/// Formats text on the thread the plugin formats on (see
/// `InitializedPlugin::run_on_format_thread`), taking the path of the file, its
/// text and the config to override for it.
pub type FormatThreadFormatter<'a> = dyn FnMut(&Path, &[u8], &ConfigKeyMap) -> FormatResult + 'a;

/// Work to do on the thread the plugin formats on, which is given a way to
/// format text there. This can be run again when the plugin has to be
/// restarted (ex. after it panicked).
pub type FormatThreadJob = Arc<dyn Fn(&mut FormatThreadFormatter) -> Result<()> + Send + Sync>;

pub struct FormatThreadRequest {
  pub config: Arc<FormatConfig>,
  pub on_host_format: HostFormatCallback,
  /// Does the same as `on_host_format` when it's able to.
  pub thread_host_format: Option<Arc<dyn ThreadHostFormat>>,
  pub token: Arc<dyn CancellationToken>,
  pub job: FormatThreadJob,
}

#[async_trait(?Send)]
pub trait InitializedPlugin {
  /// Gets the license text
  async fn license_text(&self) -> Result<String>;
  /// Gets the configuration as a collection of key value pairs.
  async fn resolved_config(&self, config: Arc<FormatConfig>) -> Result<String>;
  /// Gets the configuration's file matching info.
  async fn file_matching_info(&self, config: Arc<FormatConfig>) -> Result<FileMatchingInfo>;
  /// Gets the configuration diagnostics.
  async fn config_diagnostics(&self, config: Arc<FormatConfig>) -> Result<Vec<ConfigurationDiagnostic>>;
  /// Checks for any configuration changes based on the provided plugin config.
  async fn check_config_updates(&self, message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>>;
  /// Formats the text in memory based on the file path and file text.
  async fn format_text(&self, format_request: InitializedPluginFormatRequest) -> FormatResult;
  /// Runs the job on the thread the plugin formats on, which saves going to
  /// that thread and back for each step when the job does more than format
  /// (ex. reading the file). This errors when the plugin doesn't have a thread
  /// like that (see `has_format_thread`).
  async fn run_on_format_thread(&self, _request: FormatThreadRequest) -> Result<()> {
    anyhow::bail!("The plugin doesn't format on a thread of its own.")
  }
  /// Whether the plugin formats on a thread of its own, which jobs can be run on
  /// (see `run_on_format_thread`).
  fn has_format_thread(&self) -> bool {
    false
  }
  /// Shuts down the plugin. This is used for process plugins.
  async fn shutdown(&self) -> ();
}

#[cfg(test)]
pub struct TestPlugin {
  info: ReceivedPluginInfo,
  is_process_plugin: bool,
  initialized_test_plugin: InitializedTestPlugin,
}

#[cfg(test)]
impl TestPlugin {
  /// Makes the plugin act as a process plugin that has the provided
  /// `allow_plugin_override_config` in its plugin info.
  pub fn as_process_plugin(mut self, allow_plugin_override_config: Option<bool>) -> Self {
    self.is_process_plugin = true;
    self.info.allow_plugin_override_config = allow_plugin_override_config;
    self
  }

  /// Makes the plugin say formatting its output again never changes it.
  pub fn with_skip_stable_format(mut self) -> Self {
    self.info.skip_stable_format = true;
    self
  }

  /// Makes the plugin format a file it matches in addition to the plugin
  /// that claims the file.
  pub fn with_additive(mut self) -> Self {
    self.initialized_test_plugin.0.additive = true;
    self
  }

  pub fn new(name: &str, config_key: &str, file_extensions: Vec<&str>, file_names: Vec<&str>) -> TestPlugin {
    TestPlugin {
      info: ReceivedPluginInfo {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        config_key: config_key.to_string(),
        help_url: "https://dprint.dev/plugins/test".to_string(),
        config_schema_url: "https://plugins.dprint.dev/schemas/test.json".to_string(),
        update_url: None,
        supports_range_formatting: None,
        skip_stable_format: false,
        allow_plugin_override_config: None,
      },
      is_process_plugin: false,
      initialized_test_plugin: InitializedTestPlugin(FileMatchingInfo {
        file_extensions: file_extensions.into_iter().map(String::from).collect(),
        file_names: file_names.into_iter().map(String::from).collect(),
        additive: false,
      }),
    }
  }
}

#[cfg(test)]
#[async_trait(?Send)]
impl Plugin for TestPlugin {
  fn info(&self) -> &ReceivedPluginInfo {
    &self.info
  }

  fn is_process_plugin(&self) -> bool {
    self.is_process_plugin
  }

  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>> {
    let test_plugin: Rc<dyn InitializedPlugin> = Rc::new(self.initialized_test_plugin.clone());
    Ok(test_plugin)
  }
}

#[cfg(test)]
#[derive(Clone)]
pub struct InitializedTestPlugin(FileMatchingInfo);

#[cfg(test)]
#[async_trait(?Send)]
impl InitializedPlugin for InitializedTestPlugin {
  async fn license_text(&self) -> Result<String> {
    Ok(String::from("License Text"))
  }

  async fn resolved_config(&self, _config: Arc<FormatConfig>) -> Result<String> {
    Ok(String::from("{}"))
  }

  async fn file_matching_info(&self, _config: Arc<FormatConfig>) -> Result<FileMatchingInfo> {
    Ok(self.0.clone())
  }

  async fn config_diagnostics(&self, _config: Arc<FormatConfig>) -> Result<Vec<ConfigurationDiagnostic>> {
    Ok(vec![])
  }

  async fn check_config_updates(&self, _message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>> {
    Ok(Vec::new())
  }

  async fn format_text(&self, format_request: InitializedPluginFormatRequest) -> FormatResult {
    let file_text = String::from_utf8(format_request.file_text.to_vec())?;
    // formats the text after `embed:<extension>:` with the plugin for that extension (ex. a code block)
    if let Some((extension, embedded_text)) = file_text.strip_prefix("embed:").and_then(|text| text.split_once(':')) {
      let result = (format_request.on_host_format)(dprint_core::plugins::HostFormatRequest {
        file_path: PathBuf::from(format!("/embedded.{}", extension)),
        file_bytes: embedded_text.as_bytes().to_vec(),
        range: None,
        override_config: Default::default(),
        token: format_request.token.clone(),
      })
      .await?;
      let embedded_text = match result {
        Some(text) => String::from_utf8(text)?,
        None => embedded_text.to_string(),
      };
      return Ok(Some(format!("embed:{}:{}", extension, embedded_text).into_bytes()));
    }
    // this changes the text every time, so it's never stable
    Ok(Some(format!("{}_formatted", file_text).into_bytes()))
  }

  async fn shutdown(&self) -> () {
    // do nothing
  }
}
