use std::path::Path;
use std::sync::Arc;

use dprint_core::configuration::ConfigKeyMap;
use dprint_core::configuration::ConfigurationDiagnostic;
use dprint_core::plugins::CancellationToken;
use dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::CriticalFormatError;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatRange;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::wasm::PLUGIN_SYSTEM_SCHEMA_VERSION;
use thiserror::Error;
use wasmtime::Engine;
use wasmtime::Memory;

use crate::environment::Environment;
use crate::plugins::FormatConfig;
use crate::plugins::ReceivedPluginInfo;
use crate::plugins::ThreadHostFormat;

use super::WasmInstance;

mod v3;
mod v4;
pub mod wasi;

pub type WasmHostFormatSender = tokio::sync::mpsc::UnboundedSender<(HostFormatRequest, std::sync::mpsc::Sender<FormatResult>)>;

/// The data carried by the wasmtime `Store`. Host state lives inside the store
/// and host functions reach it through `Caller::data`/`data_mut`. A given store
/// only ever runs one schema version, so the host functions match on their variant.
pub enum WasmHostState {
  /// Used for the identity import object (compilation / plugin-info probing)
  /// where the host functions are no-ops, so no state is needed.
  Empty,
  V3(v3::ImportObjectEnvironmentV3),
  V4(v4::ImportObjectEnvironmentV4),
}

impl WasmHostState {
  pub fn set_memory(&mut self, memory: Memory) {
    match self {
      WasmHostState::Empty => {}
      WasmHostState::V3(state) => state.memory = Some(memory),
      WasmHostState::V4(state) => state.memory = Some(memory),
    }
  }

  /// Logs text the plugin wrote to stdout or stderr.
  pub fn log_output(&self, text: &str) {
    match self {
      WasmHostState::Empty | WasmHostState::V3(_) => {}
      WasmHostState::V4(state) => state.log_output(text),
    }
  }

  pub fn set_token(&mut self, token: Arc<dyn CancellationToken>) {
    match self {
      WasmHostState::Empty => {}
      WasmHostState::V3(state) => state.token = token,
      WasmHostState::V4(state) => state.token = token,
    }
  }
}

pub type Store = wasmtime::Store<WasmHostState>;
pub type Linker = wasmtime::Linker<WasmHostState>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PluginSchemaVersion {
  V3,
  V4,
}

pub trait InitializedWasmPluginInstance {
  /// Sets how the instance does host formats on its own thread.
  fn set_thread_host_format(&mut self, _thread_host_format: Option<Arc<dyn ThreadHostFormat>>) {}
  fn plugin_info(&mut self) -> Result<ReceivedPluginInfo, WasmError>;
  fn license_text(&mut self) -> Result<String, WasmError>;
  fn resolved_config(&mut self, config: &FormatConfig) -> Result<String, WasmError>;
  fn config_diagnostics(&mut self, config: &FormatConfig) -> Result<Vec<ConfigurationDiagnostic>, WasmError>;
  fn file_matching_info(&mut self, config: &FormatConfig) -> Result<FileMatchingInfo, WasmError>;
  fn check_config_updates(&mut self, message: &CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, WasmError>;
  fn format_text(
    &mut self,
    file_path: &Path,
    file_bytes: &[u8],
    range: FormatRange,
    config: &FormatConfig,
    override_config: &ConfigKeyMap,
    token: Arc<dyn CancellationToken>,
  ) -> FormatResult;
}

#[derive(Debug, Error)]
pub enum WasmError {
  #[error(transparent)]
  StackOverflow(#[from] WasmStackOverflowError),
  #[error("{0:#}")]
  Wasmtime(wasmtime::Error),
  #[error("Error serializing wasm module: {0:#}")]
  SerializeModule(wasmtime::Error),
  #[error("Error deserializing compiled wasm module: {0:#}")]
  DeserializeModule(wasmtime::Error),
  #[error("Error creating wasm compilation thread pool")]
  CreateCompileThreadPool(#[source] rayon::ThreadPoolBuildError),
  #[error(
    "Error instantiating module: The plugin was built as a WASI command (it exports _start), but it must be built as a WASI reactor (exporting _initialize)."
  )]
  WasiCommandNotSupported,
  #[error("Error instantiating module: {0:#}")]
  InstantiateModule(wasmtime::Error),
  #[error("Error initializing module: {0:#}")]
  InitializeModule(wasmtime::Error),
  #[error("Error determining plugin schema version. Are you sure this is a dprint plugin? If so, maybe try upgrading dprint.")]
  UnknownSchemaVersion,
  #[error("Invalid schema version: {actual} -- Expected: {expected}. Upgrade your dprint CLI ({exe}).")]
  SchemaVersionTooNew { actual: u32, expected: u32, exe: String },
  #[error(
    "Invalid schema version: {actual} -- Expected: {expected}. This plugin is too old for your version of dprint ({exe}). Please update the plugin manually."
  )]
  SchemaVersionTooOld { actual: u32, expected: u32, exe: String },
  #[error("Could not find memory export in plugin.")]
  MissingMemoryExport,
  #[error("Could not find export '{0}' in plugin.")]
  MissingExport(String),
  #[error("Could not find export in plugin with name '{0}'.")]
  MissingExportV3(String),
  #[error("Error creating function '{name}'. Message: {err:#}")]
  CreateFunction { name: String, err: wasmtime::Error },
  #[error(transparent)]
  MemoryAccess(#[from] wasmtime::MemoryAccessError),
  #[error(transparent)]
  TryReserve(#[from] std::collections::TryReserveError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error(transparent)]
  Json(#[from] serde_json::Error),
  #[error("{message}")]
  JsonWithContext {
    message: &'static str,
    #[source]
    err: serde_json::Error,
  },
  #[error(transparent)]
  Utf8(#[from] std::string::FromUtf8Error),
  #[error("{0}")]
  PluginResponse(String),
}

impl From<wasmtime::Error> for WasmError {
  fn from(err: wasmtime::Error) -> Self {
    WasmError::Wasmtime(err)
  }
}

/// The plugin ran out of wasm stack while formatting a file, which happens
/// when the file is nested more deeply than the plugin's recursion can go.
///
/// Formatting the file again would only run out of stack again, so it's an
/// error for that file rather than for the plugin, though the instance that
/// trapped can't be used again.
#[derive(Debug)]
pub struct WasmStackOverflowError;

impl std::fmt::Display for WasmStackOverflowError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "The plugin ran out of stack, which happens when the code is nested too deeply.")
  }
}

impl std::error::Error for WasmStackOverflowError {}

pub fn create_wasm_plugin_instance(store: Store, instance: WasmInstance) -> Result<Box<dyn InitializedWasmPluginInstance>, WasmError> {
  match instance.version() {
    PluginSchemaVersion::V3 => Ok(Box::new(v3::InitializedWasmPluginInstanceV3::new(store, instance)?)),
    PluginSchemaVersion::V4 => Ok(Box::new(v4::InitializedWasmPluginInstanceV4::new(store, instance)?)),
  }
}

/// Builds a linker whose host functions are no-ops. Used when the plugin doesn't
/// need to format via a plugin pool (compilation and plugin-info probing).
pub fn create_identity_import_object(version: PluginSchemaVersion, engine: &Engine) -> Result<Linker, WasmError> {
  let mut linker = Linker::new(engine);
  match version {
    PluginSchemaVersion::V3 => v3::add_identity_imports(&mut linker)?,
    PluginSchemaVersion::V4 => v4::add_identity_imports(&mut linker)?,
  }
  Ok(linker)
}

/// Builds a linker plus the initial store state for an instance that formats
/// text using plugins from the plugin pool.
pub fn create_pools_import_object<TEnvironment: Environment>(
  environment: TEnvironment,
  plugin_name: &str,
  version: PluginSchemaVersion,
  engine: &Engine,
  host_format_sender: WasmHostFormatSender,
) -> Result<(Linker, WasmHostState), WasmError> {
  match version {
    PluginSchemaVersion::V3 => v3::create_pools_import_object(engine, host_format_sender),
    PluginSchemaVersion::V4 => v4::create_pools_import_object(environment, plugin_name.to_string(), engine, host_format_sender),
  }
}

pub fn get_current_plugin_schema_version(module: &wasmtime::Module) -> Result<PluginSchemaVersion, WasmError> {
  fn from_exports(module: &wasmtime::Module) -> Result<u32, WasmError> {
    for export in module.exports() {
      let name = export.name();
      if matches!(name, "get_plugin_schema_version") {
        // not exactly correct, but practically ok because this has been returning v3 for many years
        return Ok(3);
      } else if let Some(version) = name.strip_prefix("dprint_plugin_version_") {
        // this is what dprint will use in the future
        if let Ok(version) = version.parse() {
          return Ok(version);
        }
      }
    }
    Err(WasmError::UnknownSchemaVersion)
  }

  let plugin_schema_version = from_exports(module)?;
  match plugin_schema_version {
    3 => Ok(PluginSchemaVersion::V3),
    4 => Ok(PluginSchemaVersion::V4),
    version if version > 4 => Err(WasmError::SchemaVersionTooNew {
      actual: plugin_schema_version,
      expected: PLUGIN_SYSTEM_SCHEMA_VERSION,
      exe: get_current_exe_display(),
    }),
    plugin_schema_version => Err(WasmError::SchemaVersionTooOld {
      actual: plugin_schema_version,
      expected: PLUGIN_SYSTEM_SCHEMA_VERSION,
      exe: get_current_exe_display(),
    }),
  }
}

/// Gives a [`WasmStackOverflowError`] for the error of a call into the plugin
/// that ran out of stack, so it can be told apart from other traps.
fn map_call_error(err: wasmtime::Error) -> WasmError {
  if matches!(err.downcast_ref::<wasmtime::Trap>(), Some(wasmtime::Trap::StackOverflow)) {
    WasmError::StackOverflow(WasmStackOverflowError)
  } else {
    WasmError::Wasmtime(err)
  }
}

/// Makes a failed call that formats a critical error, which drops the
/// instance, keeping a [`WasmStackOverflowError`] where it can be found.
fn critical_format_error(err: WasmError) -> FormatError {
  match err {
    WasmError::StackOverflow(err) => CriticalFormatError(FormatError::new(err)).into(),
    err => CriticalFormatError(FormatError::new(err)).into(),
  }
}

/// Decodes the text of the error a plugin gave for a file, replacing any
/// invalid UTF-8.
///
/// The text may quote the file (ex. a syntax error showing the source line),
/// so it's not always valid UTF-8 (ex. for a Latin-1 file, or a quote that
/// cuts a character in half). That doesn't mean the instance is broken, so
/// it's not a critical error.
fn decode_error_text(bytes: Vec<u8>) -> String {
  // only copies the text when it's not valid
  String::from_utf8(bytes).unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn get_current_exe_display() -> String {
  std::env::current_exe()
    .ok()
    .map(|p| p.display().to_string())
    .unwrap_or_else(|| "<unknown path>".to_string())
}

#[cfg(test)]
mod test {
  use dprint_core::plugins::FormatConfigId;
  use dprint_core::plugins::NullCancellationToken;

  use super::*;
  use crate::plugins::implementations::wasm::WasmModuleCreator;
  use crate::plugins::implementations::wasm::load_instance::load_instance;

  #[test]
  fn replaces_invalid_utf8_in_v3_error_text() {
    assert_replaces_invalid_utf8_in_error_text(v3_plugin_with_error_text);
  }

  #[test]
  fn replaces_invalid_utf8_in_v4_error_text() {
    assert_replaces_invalid_utf8_in_error_text(v4_plugin_with_error_text);
  }

  fn assert_replaces_invalid_utf8_in_error_text(plugin_wat: fn(&[u8]) -> String) {
    let cases: [(&[u8], &str); 3] = [
      // ex. a syntax error quoting a latin-1 file
      (b"unexpected \"caf\xe9\"", "unexpected \"caf\u{FFFD}\""),
      // ex. a quote that cuts the last character in half
      (b"invalid escape sequence \\x1\xc3", "invalid escape sequence \\x1\u{FFFD}"),
      ("unexpected \"café\"".as_bytes(), "unexpected \"café\""),
    ];
    for (error_text, expected) in cases {
      let err = format_with_plugin(&plugin_wat(error_text)).unwrap_err();
      // an error for the file, rather than one that restarts the plugin and then stops formatting
      assert!(err.downcast_ref::<CriticalFormatError>().is_none(), "{err:#}");
      assert_eq!(err.to_string(), expected);
    }
  }

  fn format_with_plugin(plugin_wat: &str) -> FormatResult {
    let module = WasmModuleCreator::default()
      .create_from_wasm_bytes(&wat::parse_str(plugin_wat).unwrap())
      .unwrap();
    let linker = create_identity_import_object(module.version(), module.engine()).unwrap();
    let mut store = module.new_store(WasmHostState::Empty);
    let instance = load_instance(&mut store, &module, linker).unwrap();
    let config = FormatConfig {
      id: FormatConfigId::from_raw(1),
      global: Default::default(),
      plugin: Default::default(),
    };
    create_wasm_plugin_instance(store, instance).unwrap().format_text(
      Path::new("/file.txt"),
      b"text",
      None,
      &config,
      &Default::default(),
      Arc::new(NullCancellationToken),
    )
  }

  /// A v3 plugin that fails to format any file with the provided error text.
  fn v3_plugin_with_error_text(error_text: &[u8]) -> String {
    format!(
      r#"(module
        (memory (export "memory") 1)
        ;; the shared bytes only hold the error text, and the buffer is after it
        (data (i32.const 0) "{}")
        (func (export "get_plugin_schema_version") (result i32) (i32.const 3))
        (func (export "get_wasm_memory_buffer_size") (result i32) (i32.const 1024))
        (func (export "get_wasm_memory_buffer") (result i32) (i32.const 1024))
        (func (export "clear_shared_bytes") (param i32))
        (func (export "add_to_shared_bytes_from_buffer") (param i32))
        (func (export "set_buffer_with_shared_bytes") (param $offset i32) (param $length i32)
          (memory.copy (i32.const 1024) (local.get $offset) (local.get $length)))
        (func (export "set_global_config"))
        (func (export "set_plugin_config"))
        (func (export "set_file_path"))
        (func (export "format") (result i32) (i32.const 2))
        (func (export "get_error_text") (result i32) (i32.const {})))"#,
      wat_string(error_text),
      error_text.len(),
    )
  }

  /// A v4 plugin that fails to format any file with the provided error text.
  fn v4_plugin_with_error_text(error_text: &[u8]) -> String {
    format!(
      r#"(module
        (memory (export "memory") 1)
        ;; the shared bytes are the error text when the host reads them, and
        ;; what the host writes goes after it
        (data (i32.const 0) "{}")
        (func (export "dprint_plugin_version_4") (result i32) (i32.const 4))
        (func (export "get_shared_bytes_ptr") (result i32) (i32.const 0))
        (func (export "clear_shared_bytes") (param i32) (result i32) (i32.const 1024))
        (func (export "register_config") (param i32))
        (func (export "set_file_path"))
        (func (export "format") (param i32) (result i32) (i32.const 2))
        (func (export "get_error_text") (result i32) (i32.const {})))"#,
      wat_string(error_text),
      error_text.len(),
    )
  }

  /// Escapes every byte for a WAT string, which may hold any bytes.
  fn wat_string(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("\\{byte:02x}")).collect()
  }
}
