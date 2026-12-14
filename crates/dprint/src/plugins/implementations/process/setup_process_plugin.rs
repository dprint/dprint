use dprint_core::plugins::FormatError;
use dprint_core::plugins::error_to_string;
use dprint_core::plugins::process::ProcessPluginCommunicator;
use dprint_core::plugins::process::ProcessPluginCommunicatorOptions;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use thiserror::Error;

use crate::environment::Environment;
use crate::plugins::implementations::SetupPluginDest;
use crate::plugins::implementations::SetupPluginResult;
use crate::plugins::implementations::wasm::SetupWasmPluginError;
use crate::plugins::implementations::wasm::setup_wasm_plugin;
use crate::utils::Downloader;
use crate::utils::ExtractZipError;
use crate::utils::LogLevel;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::ResolveUrlOrFilePathError;
use crate::utils::UntrustedDownloadError;
use crate::utils::VerifyChecksumError;
use crate::utils::extract_zip;
use crate::utils::fetch_file_or_url_bytes;
use crate::utils::fs::get_atomic_path;
use crate::utils::resolve_url_or_file_path_to_path_source;
use crate::utils::verify_sha256_checksum;

#[derive(Debug, Error)]
pub enum ParseProcessPluginFileError {
  #[error("Error deserializing plugin file. This might mean you're using an old version of dprint")]
  Deserialize(#[source] serde_json::Error),
  #[error("Expected schema version 2, but found {0}. This may indicate you need to upgrade your CLI version or plugin.")]
  InvalidSchemaVersion(String),
  #[error("Unsupported plugin kind: {0}\nOnly process plugins are supported by this version of dprint. Please upgrade your CLI.")]
  UnsupportedKind(String),
  #[error(transparent)]
  Json(#[from] serde_json::Error),
}

#[derive(Debug, Error)]
pub enum GetOsPathError {
  #[error("Unsupported operating system: {0}")]
  UnsupportedOs(String),
  #[error("Unsupported CPU architecture: {arch} ({os})")]
  UnsupportedArch { arch: String, os: String },
}

#[derive(Debug, Error)]
pub enum SetupProcessPluginError {
  #[error(transparent)]
  ParsePluginFile(#[from] ParseProcessPluginFileError),
  #[error(transparent)]
  GetOsPath(#[from] GetOsPathError),
  #[error(transparent)]
  ResolvePath(#[from] ResolveUrlOrFilePathError),
  #[error(transparent)]
  ExtractZip(#[from] ExtractZipError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error(transparent)]
  Communicator(#[from] FormatError),
  #[error(transparent)]
  SetupWasm(#[from] SetupWasmPluginError),
  #[error("Plugin zip file did not contain required executable at: {}", .0.display())]
  MissingExecutable(PathBuf),
  #[error("Plugin zip file did not contain the file at {} that's in the command of the process plugin's manifest file.", .0.display())]
  MissingCommandFile(PathBuf),
  #[error("The command in the process plugin's manifest file for '{reference}' was empty. It must start with the executable to run.")]
  EmptyCommand { reference: String },
  #[error("Invalid item '{item}' in the command of the process plugin's manifest file for '{reference}'. {reason}")]
  InvalidCommandItem { reference: String, item: String, reason: &'static str },
  #[error(
    "Invalid checksum found within process plugin's manifest file for '{reference}'. This is likely a bug in the process plugin. Please report it.\n\n{err}"
  )]
  InvalidChecksum { reference: String, err: VerifyChecksumError },
  #[error("Expected a checksum in the process plugin's manifest file for '{reference}' because it's downloaded or in an npm package.")]
  MissingChecksum { reference: String },
  #[error("The process plugin's manifest file has a command for '{reference}', which is a Wasm plugin. Remove the command.")]
  CommandForWasm { reference: String },
}

impl SetupProcessPluginError {
  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self {
      Self::ResolvePath(err) => err.as_untrusted_download(),
      Self::ParsePluginFile(_)
      | Self::GetOsPath(_)
      | Self::ExtractZip(_)
      | Self::Io(_)
      | Self::Communicator(_)
      | Self::SetupWasm(_)
      | Self::MissingExecutable(_)
      | Self::MissingCommandFile(_)
      | Self::EmptyCommand { .. }
      | Self::InvalidCommandItem { .. }
      | Self::InvalidChecksum { .. }
      | Self::MissingChecksum { .. }
      | Self::CommandForWasm { .. } => None,
    }
  }
}

/// How to start a process plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessPluginCommand {
  pub executable_file_path: PathBuf,
  /// Arguments that go before the ones dprint provides to the process plugin.
  pub args: Vec<String>,
  /// The working directory to start it in, which is otherwise dprint's.
  pub current_dir: Option<PathBuf>,
}

impl ProcessPluginCommand {
  /// Runs the plugin's own executable.
  pub fn executable(executable_file_path: PathBuf) -> Self {
    Self {
      executable_file_path,
      args: Vec::new(),
      current_dir: None,
    }
  }

  /// Resolves the `command` of a process plugin's manifest file, where the
  /// items that start with `./` are paths in the plugin's directory and the
  /// executable is otherwise looked up on the path (ex. `node`).
  ///
  /// It's started in the plugin's directory so that what it runs doesn't
  /// depend on the files where dprint runs (ex. an interpreter's
  /// configuration file or a relative path in an argument), which a user
  /// approving the plugin doesn't approve.
  pub fn from_manifest_command(plugin_dir: &Path, command: &[String]) -> Self {
    let resolve = |item: &String| match item.strip_prefix("./") {
      Some(sub_path) => plugin_dir.join(sub_path).to_string_lossy().into_owned(),
      None => item.clone(),
    };
    let mut items = command.iter().map(resolve);
    Self {
      executable_file_path: PathBuf::from(items.next().unwrap_or_default()),
      args: items.collect(),
      current_dir: Some(plugin_dir.to_path_buf()),
    }
  }

  /// Gets a command that also works in the tests (see `get_test_safe_executable_path`).
  pub fn into_test_safe(self, version: &str, environment: &impl Environment) -> Self {
    if environment.is_real() {
      return self;
    }
    // an executable that's looked up on the path is already a real one
    let is_on_path = self.executable_file_path.parent().is_none_or(|parent| parent.as_os_str().is_empty());
    let executable_file_path = if is_on_path {
      self.executable_file_path
    } else {
      // absolute because a relative path may be resolved in the working directory it's started in
      std::path::absolute(super::get_test_safe_executable_path(version, self.executable_file_path, environment)).unwrap()
    };
    // the plugin's directory is in memory, so it's started in a real one
    let current_dir = self.current_dir.map(|_| {
      let dir = PathBuf::from("temp");
      #[allow(clippy::disallowed_methods)]
      let _ = std::fs::create_dir(&dir);
      std::path::absolute(dir).unwrap()
    });
    Self {
      executable_file_path,
      args: self.args,
      current_dir,
    }
  }
}

fn get_plugin_executable_file_name(plugin_name: &str) -> String {
  if cfg!(target_os = "windows") {
    format!("{}.exe", plugin_name)
  } else {
    plugin_name.to_string()
  }
}

/// Takes a url or file path and extracts the plugin into the destination's
/// process directory. Returns the executable file path once complete.
/// If `pre_resolved_executable` is provided (npm-installed process plugins), the
/// executable is run in place from its per-platform npm package
/// and nothing is extracted. Otherwise the reference inside `plugin_file_bytes`
/// is fetched as a zip and extracted, which is staged in a sibling temp dir and
/// renamed into place so a crash mid-extract can't leave a half-populated cache.
/// When the reference or pre-resolved executable is a Wasm file, that's set up
/// as a Wasm plugin instead (ex. a fallback in `any` for the platforms without
/// an executable).
pub async fn setup_process_plugin<TEnvironment: Environment>(
  url_or_file_path: &PathSource,
  plugin_file_bytes: &[u8],
  pre_resolved_executable: Option<crate::plugins::npm_resolution::PreResolvedProcessPluginExecutable>,
  allows_unpinned_local_files: bool,
  dest: &SetupPluginDest,
  downloader: &Downloader<TEnvironment>,
) -> Result<SetupPluginResult, SetupProcessPluginError> {
  let environment = downloader.environment();
  if let Some(executable) = pre_resolved_executable {
    if is_wasm_path(&executable.executable_path) {
      let executable_source = PathSource::new_local(environment.canonicalize(&executable.executable_path)?);
      let wasm_bytes = environment.read_file_bytes(&executable.executable_path)?;
      return Ok(setup_wasm_plugin(&executable_source, wasm_bytes, &dest.wasm_file_path, environment).await?);
    }
    let command = ProcessPluginCommand::executable(executable.executable_path.clone());
    let plugin_info = start_communicator_and_collect_info(command, &executable.version, executable.name, environment).await?;
    return Ok(SetupPluginResult {
      plugin_info,
      file_path: executable.executable_path,
      plugin_kind: PluginKind::Process,
      executable_sub_path: None,
      process_command: None,
    });
  }

  let reference_bytes = get_manifest_reference_bytes(url_or_file_path, plugin_file_bytes, allows_unpinned_local_files, downloader).await?;
  if is_wasm_reference(&reference_bytes.source) {
    return Ok(setup_wasm_plugin(&reference_bytes.source, reference_bytes.bytes, &dest.wasm_file_path, environment).await?);
  }

  let dest_dir_path = &dest.process_dir_path;
  let result = setup_from_zip(dest_dir_path, reference_bytes, environment).await;

  match result {
    Ok(result) => Ok(result),
    Err(err) => {
      log_debug!(environment, "Failed setting up process plugin. {}", error_to_string(&err));
      // failed, so delete the dir if it exists
      environment.try_remove_dir_all(dest_dir_path);
      Err(err)
    }
  }
}

async fn setup_from_zip<TEnvironment: Environment>(
  plugin_cache_dir_path: &Path,
  reference_bytes: ManifestReferenceBytes,
  environment: &TEnvironment,
) -> Result<SetupPluginResult, SetupProcessPluginError> {
  let ManifestReferenceBytes {
    name: plugin_name,
    version: plugin_version,
    bytes: zip_bytes,
    command: manifest_command,
    source: _,
  } = reference_bytes;
  // stage the extract in a sibling temp dir so a crash mid-extract can't
  // leave the destination half-populated for a future run to mistake as
  // "already set up". Caller's fs_lock prevents a competing setup against
  // the same source.
  let temp_dir = get_atomic_path(environment, plugin_cache_dir_path);
  environment.mk_dir_all(&temp_dir)?;
  if let Err(err) = extract_zip(&format!("Extracting zip for {}", plugin_name), &zip_bytes, &temp_dir, environment) {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err.into());
  }
  // a command runs what it says instead of the plugin's own executable
  let executable_sub_path = match &manifest_command {
    Some(_) => None,
    None => Some(get_plugin_executable_file_name(&plugin_name)),
  };
  let missing_file_err = match (&manifest_command, &executable_sub_path) {
    (Some(command), _) => get_command_plugin_files(command)
      .map(|sub_path| temp_dir.join(sub_path))
      .find(|path| !environment.path_exists(path))
      .map(SetupProcessPluginError::MissingCommandFile),
    (None, Some(executable_sub_path)) => Some(temp_dir.join(executable_sub_path))
      .filter(|path| !environment.path_exists(path))
      .map(SetupProcessPluginError::MissingExecutable),
    (None, None) => None,
  };
  if let Some(err) = missing_file_err {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err);
  }
  // remove any existing directory before moving the staged extract into place.
  // surface a removal failure directly — otherwise the rename below fails with
  // a confusing "directory not empty" error that hides the real cause.
  if let Err(err) = environment.remove_dir_all(plugin_cache_dir_path) {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err.into());
  }
  if let Err(err) = environment.rename(&temp_dir, plugin_cache_dir_path) {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err.into());
  }

  // the file path of a plugin with a command is its directory, which is what's checked to still exist
  let file_path = plugin_cache_dir_path.join(executable_sub_path.as_deref().unwrap_or_default());
  let command = match &manifest_command {
    Some(command) => ProcessPluginCommand::from_manifest_command(plugin_cache_dir_path, command),
    None => ProcessPluginCommand::executable(file_path.clone()),
  };
  let plugin_info = start_communicator_and_collect_info(command, &plugin_version, plugin_name, environment).await?;
  Ok(SetupPluginResult {
    plugin_info,
    file_path,
    plugin_kind: PluginKind::Process,
    executable_sub_path,
    process_command: manifest_command,
  })
}

async fn start_communicator_and_collect_info<TEnvironment: Environment>(
  command: ProcessPluginCommand,
  plugin_version: &str,
  plugin_name: String,
  environment: &TEnvironment,
) -> Result<crate::plugins::ReceivedPluginInfo, SetupProcessPluginError> {
  let command = command.into_test_safe(plugin_version, environment);
  let communicator = ProcessPluginCommunicator::new_with_args(ProcessPluginCommunicatorOptions {
    executable_file_path: &command.executable_file_path,
    args: &command.args,
    current_dir: command.current_dir.as_deref(),
    is_init: true,
    on_std_err: {
      let environment = environment.clone();
      move |error_message| {
        // consider messages from process plugins as warnings
        if environment.log_level().is_warn() {
          environment.log_stderr_with_context(LogLevel::Warn, &error_message, &plugin_name);
        }
      }
    },
  })
  .await?;
  let plugin_info = communicator.plugin_info().await?;
  communicator.shutdown().await;
  Ok(plugin_info)
}

/// The executable that a local process plugin manifest (plugin.json)
/// references for the current platform instead of a zip file, which is run in
/// place (ex. one built in the same repository).
pub struct LocalManifestExecutable {
  pub name: String,
  pub version: String,
  pub path: PathBuf,
  /// The checksum of the executable in the manifest, which is optional.
  pub checksum: Option<String>,
}

/// Gets the executable that a local manifest references for the current
/// platform, which is `None` when it references something else (ex. a zip
/// file) or the manifest is invalid, which setting it up reports.
pub fn get_local_manifest_executable(manifest_source: &PathSource, manifest_bytes: &[u8], environment: &impl Environment) -> Option<LocalManifestExecutable> {
  if !manifest_source.is_local() {
    return None;
  }
  let plugin_file = parse_process_plugin_file(manifest_bytes).ok()?;
  let plugin_path = get_os_path(&plugin_file, environment).ok()?;
  // a command is for what's in a zip file
  if plugin_path.command.is_some() {
    return None;
  }
  let reference = resolve_url_or_file_path_to_path_source(&plugin_path.reference, &manifest_source.parent(), environment).ok()?;
  if !reference.is_local_executable() {
    return None;
  }
  Some(LocalManifestExecutable {
    path: reference.maybe_local_path()?.as_ref().to_path_buf(),
    checksum: plugin_path.checksum.clone(),
    name: plugin_file.name,
    version: plugin_file.version,
  })
}

/// Gets the file next to a local manifest that the manifest references for the
/// current platform without a checksum (ex. an executable it builds), which
/// is `None` when there isn't one or the manifest is invalid.
pub fn get_local_manifest_unpinned_file(manifest_source: &PathSource, manifest_bytes: &[u8], environment: &impl Environment) -> Option<PathBuf> {
  if !manifest_source.is_local() {
    return None;
  }
  let plugin_file = parse_process_plugin_file(manifest_bytes).ok()?;
  let plugin_path = get_os_path(&plugin_file, environment).ok()?;
  if plugin_path.checksum.is_some() {
    return None;
  }
  let reference = resolve_url_or_file_path_to_path_source(&plugin_path.reference, &manifest_source.parent(), environment).ok()?;
  Some(reference.maybe_local_path()?.as_ref().to_path_buf())
}

/// Gets whether the manifest has a checksum for what it references for the
/// current platform, which is `true` when the manifest is invalid (setting it
/// up reports that).
pub fn is_manifest_reference_pinned(manifest_bytes: &[u8], environment: &impl Environment) -> bool {
  let Ok(plugin_file) = parse_process_plugin_file(manifest_bytes) else {
    return true;
  };
  get_os_path(&plugin_file, environment).map_or(true, |plugin_path| plugin_path.checksum.is_some())
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcessPluginFile {
  pub schema_version: u32,
  pub name: String,
  pub version: String,
  #[serde(rename = "linux-x86_64")]
  pub linux_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-x86_64-musl")]
  pub linux_x86_64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-aarch64")]
  pub linux_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-aarch64-musl")]
  pub linux_aarch64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-riscv64")]
  pub linux_riscv64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-riscv64-musl")]
  pub linux_riscv64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-loongarch64")]
  pub linux_loongarch64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-loongarch64-musl")]
  pub linux_loongarch64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-powerpc64")]
  pub linux_powerpc64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-powerpc64-musl")]
  pub linux_powerpc64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-s390x")]
  pub linux_s390x: Option<ProcessPluginPath>,
  #[serde(rename = "android-x86_64")]
  pub android_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "android-aarch64")]
  pub android_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "freebsd-x86_64")]
  pub freebsd_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "freebsd-aarch64")]
  pub freebsd_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "darwin-x86_64")]
  pub darwin_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "darwin-aarch64")]
  pub darwin_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "windows-x86_64")]
  pub windows_x64_64: Option<ProcessPluginPath>,
  #[serde(rename = "windows-aarch64")]
  pub windows_aarch64: Option<ProcessPluginPath>,
  /// What's used when there isn't anything for the current platform (ex. a
  /// zip file with a script that's run by an interpreter on the path or a
  /// Wasm plugin).
  pub any: Option<ProcessPluginPath>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcessPluginPath {
  /// A zip file with the plugin's executable or a Wasm plugin (a `.wasm` file).
  pub reference: String,
  /// The SHA-256 checksum of what the reference is, which is only optional for
  /// a file next to a local manifest that the config file references because
  /// nothing is downloaded.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub checksum: Option<String>,
  /// The executable and arguments to run instead of the plugin's executable
  /// in the zip file (ex. `["node", "./main.mjs"]`). The items that start
  /// with `./` are paths in the extracted zip file and the executable is
  /// otherwise looked up on the path.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub command: Option<Vec<String>>,
}

/// What a process plugin's manifest references for the current platform,
/// which is a zip file or a Wasm file.
struct ManifestReferenceBytes {
  name: String,
  version: String,
  source: PathSource,
  bytes: Vec<u8>,
  command: Option<Vec<String>>,
}

async fn get_manifest_reference_bytes<TEnvironment: Environment>(
  url_or_file_path: &PathSource,
  plugin_file_bytes: &[u8],
  allows_unpinned_local_files: bool,
  downloader: &Downloader<TEnvironment>,
) -> Result<ManifestReferenceBytes, SetupProcessPluginError> {
  let environment = downloader.environment();
  let plugin_file = parse_process_plugin_file(plugin_file_bytes)?;
  let plugin_path = get_os_path(&plugin_file, environment)?;
  let reference_source = resolve_url_or_file_path_to_path_source(&plugin_path.reference, &url_or_file_path.parent(), environment)?;
  if let Some(command) = &plugin_path.command {
    if is_wasm_reference(&reference_source) {
      return Err(SetupProcessPluginError::CommandForWasm {
        reference: plugin_path.reference.clone(),
      });
    }
    validate_manifest_command(command, &plugin_path.reference)?;
  }
  // IMPORTANT: Only the local file of a local manifest that the config file references
  // is trusted without a checksum, which is what the user put there, and not what a
  // remote manifest says to read or what's in an npm package (ex. in node_modules).
  if plugin_path.checksum.is_none() && !(allows_unpinned_local_files && url_or_file_path.is_local() && reference_source.is_local()) {
    return Err(SetupProcessPluginError::MissingChecksum {
      reference: plugin_path.reference.clone(),
    });
  }
  let reference_bytes = fetch_file_or_url_bytes(&reference_source, downloader).await?;
  if let Some(checksum) = &plugin_path.checksum
    && let Err(err) = verify_sha256_checksum(&reference_bytes, checksum)
  {
    return Err(SetupProcessPluginError::InvalidChecksum {
      reference: plugin_path.reference.clone(),
      err,
    });
  }

  Ok(ManifestReferenceBytes {
    command: plugin_path.command.clone(),
    name: plugin_file.name,
    version: plugin_file.version,
    source: reference_source,
    bytes: reference_bytes,
  })
}

pub fn parse_process_plugin_file(bytes: &[u8]) -> Result<ProcessPluginFile, ParseProcessPluginFileError> {
  let plugin_file: Value = serde_json::from_slice(bytes).map_err(ParseProcessPluginFileError::Deserialize)?;

  verify_plugin_file(&plugin_file)?;

  Ok(serde_json::value::from_value(plugin_file)?)
}

fn verify_plugin_file(plugin_file: &Value) -> Result<(), ParseProcessPluginFileError> {
  let schema_version = plugin_file.as_object().and_then(|o| o.get("schemaVersion")).and_then(|v| v.as_u64());
  if schema_version != Some(2) {
    return Err(ParseProcessPluginFileError::InvalidSchemaVersion(
      schema_version.map(|v| v.to_string()).unwrap_or_else(|| "no property".to_string()),
    ));
  }

  let kind = plugin_file.as_object().and_then(|o| o.get("kind")).and_then(|v| v.as_str());

  if let Some(kind) = kind
    && kind != "process"
  {
    return Err(ParseProcessPluginFileError::UnsupportedKind(kind.to_string()));
  }

  Ok(())
}

pub fn get_os_path<'a>(plugin_file: &'a ProcessPluginFile, environment: &impl Environment) -> Result<&'a ProcessPluginPath, GetOsPathError> {
  let arch = environment.cpu_arch();
  let os = environment.os();
  let path = match os.as_str() {
    // without glibc's dynamic loader (ex. NixOS without nix-ld), a glibc build
    // can't run, so prefer the statically linked musl build
    "linux" if !has_glibc_dynamic_loader(environment) => with_x86_64_fallback(&arch, |arch| get_linux_musl_path(plugin_file, arch))
      .or_else(|| with_x86_64_fallback(&arch, |arch| get_linux_path(plugin_file, arch))),
    // a statically linked musl build can run anywhere, so use it when there's no glibc build
    "linux" => with_x86_64_fallback(&arch, |arch| {
      get_linux_path(plugin_file, arch).or_else(|| get_linux_musl_path(plugin_file, arch))
    }),
    "linux-musl" => with_x86_64_fallback(&arch, |arch| get_linux_musl_path(plugin_file, arch)),
    // android (Termux) uses bionic libc, so it's neither linux nor linux-musl
    "android" => match arch.as_str() {
      "x86_64" => plugin_file.android_x86_64.as_ref(),
      "aarch64" => plugin_file.android_aarch64.as_ref().or(plugin_file.android_x86_64.as_ref()),
      _ => None,
    },
    "freebsd" => match arch.as_str() {
      "x86_64" => plugin_file.freebsd_x86_64.as_ref(),
      "aarch64" => plugin_file.freebsd_aarch64.as_ref(),
      _ => None,
    },
    "macos" => match arch.as_str() {
      "x86_64" => plugin_file.darwin_x86_64.as_ref(),
      "aarch64" => plugin_file.darwin_aarch64.as_ref().or(plugin_file.darwin_x86_64.as_ref()),
      _ => None,
    },
    "windows" => match arch.as_str() {
      "x86_64" => plugin_file.windows_x64_64.as_ref(),
      "aarch64" => plugin_file.windows_aarch64.as_ref().or(plugin_file.windows_x64_64.as_ref()),
      _ => None,
    },
    _ => return plugin_file.any.as_ref().ok_or(GetOsPathError::UnsupportedOs(os)),
  };

  match path.or(plugin_file.any.as_ref()) {
    Some(path) => Ok(path),
    None => {
      log_debug!(environment, "Plugin File -- {:#?}", plugin_file);
      Err(GetOsPathError::UnsupportedArch { arch, os })
    }
  }
}

/// Gets the platform that's used to pick the build of a process plugin in its
/// manifest, which differs from the operating system on Linux without glibc's
/// dynamic loader (see `get_os_path`).
pub fn get_process_plugin_platform(environment: &impl Environment) -> String {
  let os = environment.os();
  if os == "linux" && !has_glibc_dynamic_loader(environment) {
    "linux-no-glibc".to_string()
  } else {
    os
  }
}

/// Gets whether glibc's dynamic loader (the ELF interpreter of executables
/// linked against glibc) is at its standard path for the CPU architecture. It's
/// not on NixOS without nix-ld or on musl distributions, so process plugins
/// built against glibc can't run there.
///
/// NixOS puts a stub there by default (`environment.stub-ld`), which only says
/// that it can't run the executable, so that isn't considered to be one.
fn has_glibc_dynamic_loader(environment: &impl Environment) -> bool {
  let loader_path = match environment.cpu_arch().as_str() {
    "x86_64" => "/lib64/ld-linux-x86-64.so.2",
    "aarch64" => "/lib/ld-linux-aarch64.so.1",
    "riscv64" => "/lib/ld-linux-riscv64-lp64d.so.1",
    "loongarch64" => "/lib64/ld-linux-loongarch-lp64d.so.1",
    "powerpc64" => "/lib64/ld64.so.2",
    "s390x" => "/lib/ld64.so.1",
    // unknown, so assume it's there
    _ => return true,
  };
  match environment.canonicalize(loader_path) {
    // it's a symlink to the stub's file in the Nix store (ex. `/nix/store/<hash>-stub-ld`)
    Ok(path) => !path.to_string_lossy().ends_with("-stub-ld") && environment.path_is_file(&path),
    Err(_) => false,
  }
}

/// Gets the build for the CPU architecture or, on aarch64, the x86_64 build,
/// which may run emulated.
fn with_x86_64_fallback<'a>(arch: &str, get_path: impl Fn(&str) -> Option<&'a ProcessPluginPath>) -> Option<&'a ProcessPluginPath> {
  get_path(arch).or_else(|| if arch == "aarch64" { get_path("x86_64") } else { None })
}

fn get_linux_path<'a>(plugin_file: &'a ProcessPluginFile, arch: &str) -> Option<&'a ProcessPluginPath> {
  match arch {
    "x86_64" => plugin_file.linux_x86_64.as_ref(),
    "aarch64" => plugin_file.linux_aarch64.as_ref(),
    "riscv64" => plugin_file.linux_riscv64.as_ref(),
    "loongarch64" => plugin_file.linux_loongarch64.as_ref(),
    "powerpc64" => plugin_file.linux_powerpc64.as_ref(),
    "s390x" => plugin_file.linux_s390x.as_ref(),
    _ => None,
  }
}

fn get_linux_musl_path<'a>(plugin_file: &'a ProcessPluginFile, arch: &str) -> Option<&'a ProcessPluginPath> {
  match arch {
    "x86_64" => plugin_file.linux_x86_64_musl.as_ref(),
    "aarch64" => plugin_file.linux_aarch64_musl.as_ref(),
    "riscv64" => plugin_file.linux_riscv64_musl.as_ref(),
    "loongarch64" => plugin_file.linux_loongarch64_musl.as_ref(),
    "powerpc64" => plugin_file.linux_powerpc64_musl.as_ref(),
    _ => None,
  }
}

/// Validates the `command` of a process plugin's manifest file, which may
/// only run an executable on the path or files in the plugin's zip file.
fn validate_manifest_command(command: &[String], reference: &str) -> Result<(), SetupProcessPluginError> {
  let invalid_item = |item: &str, reason: &'static str| SetupProcessPluginError::InvalidCommandItem {
    reference: reference.to_string(),
    item: item.to_string(),
    reason,
  };
  let Some(executable) = command.first() else {
    return Err(SetupProcessPluginError::EmptyCommand {
      reference: reference.to_string(),
    });
  };
  // a relative path that doesn't start with `./` would depend on the working
  // directory (platform specific for the executable) and an absolute one isn't in the zip file
  if !executable.starts_with("./") && executable.contains(['/', '\\', ':']) {
    return Err(invalid_item(
      executable,
      "The executable must be a name that's looked up on the path (ex. `node`) or a path in the zip file that starts with `./`.",
    ));
  }
  for item in command {
    if item.is_empty() {
      return Err(invalid_item(item, "Items can't be empty."));
    }
    if let Some(sub_path) = item.strip_prefix("./")
      && !is_path_in_dir(sub_path)
    {
      return Err(invalid_item(item, "A path that starts with `./` must be a file in the zip file."));
    }
  }
  Ok(())
}

/// Gets whether a relative path stays in the directory it's relative to, which
/// checks for both separators so it's the same on every platform.
fn is_path_in_dir(sub_path: &str) -> bool {
  !sub_path.is_empty() && !sub_path.contains(':') && !sub_path.starts_with(['/', '\\']) && sub_path.split(['/', '\\']).all(|segment| segment != "..")
}

/// Gets whether what a manifest references is a Wasm file, which is
/// identified by its extension like a Wasm plugin in a config file.
fn is_wasm_reference(source: &PathSource) -> bool {
  // an npm package's kind defaults to Wasm without an extension
  !matches!(source, PathSource::Npm(_)) && source.plugin_kind() == Some(PluginKind::Wasm)
}

fn is_wasm_path(path: &Path) -> bool {
  path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wasm"))
}

/// Gets the paths of the files in the plugin's directory that are in a
/// manifest's command (the items that start with `./`), relative to it.
fn get_command_plugin_files(command: &[String]) -> impl Iterator<Item = &str> {
  command.iter().filter_map(|item| item.strip_prefix("./"))
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  fn ensure_only_process_kind_allowed() {
    assert!(verify_plugin_file(&serde_json::from_slice(r#"{ "schemaVersion": 2, "kind": "process" }"#.as_bytes()).unwrap()).is_ok(),);
    assert!(verify_plugin_file(&serde_json::from_slice(r#"{ "schemaVersion": 2 }"#.as_bytes()).unwrap()).is_ok(),);
    assert_eq!(
      verify_plugin_file(&serde_json::from_slice(r#"{ "schemaVersion": 2, "kind": "other" }"#.as_bytes()).unwrap())
        .err()
        .unwrap()
        .to_string(),
      "Unsupported plugin kind: other\nOnly process plugins are supported by this version of dprint. Please upgrade your CLI.",
    );
  }

  #[test]
  fn prefers_musl_build_without_glibc_dynamic_loader() {
    let plugin_file = parse_process_plugin_file(
      r#"{
        "schemaVersion": 2,
        "name": "test-plugin",
        "version": "0.1.0",
        "linux-x86_64": { "reference": "./glibc.zip", "checksum": "a" },
        "linux-x86_64-musl": { "reference": "./musl.zip", "checksum": "b" }
      }"#
        .as_bytes(),
    )
    .unwrap();
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch("x86_64");
    environment.mk_dir_all("/lib64").unwrap();
    environment.write_file("/lib64/ld-linux-x86-64.so.2", "").unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./glibc.zip");
    assert_eq!(get_process_plugin_platform(&environment), "linux");

    environment.remove_file("/lib64/ld-linux-x86-64.so.2").unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./musl.zip");
    assert_eq!(get_process_plugin_platform(&environment), "linux-no-glibc");

    // NixOS's stub isn't a dynamic loader, but nix-ld is
    for (canonical_path, expected) in [
      ("/nix/store/abc-stub-ld", "./musl.zip"),
      ("/nix/store/def-nix-ld/libexec/nix-ld", "./glibc.zip"),
    ] {
      let environment = crate::environment::TestEnvironment::new();
      environment.set_os("linux");
      environment.set_cpu_arch("x86_64");
      environment.mk_dir_all(Path::new(canonical_path).parent().unwrap()).unwrap();
      environment.write_file(canonical_path, "").unwrap();
      environment.add_canonical_symlink("/lib64/ld-linux-x86-64.so.2", canonical_path);
      assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, expected);
    }

    // musl systems keep using the musl build regardless
    environment.set_os("linux-musl");
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./musl.zip");
  }

  #[test]
  fn falls_back_to_musl_build_with_glibc_dynamic_loader() {
    let plugin_file = parse_process_plugin_file(
      r#"{
        "schemaVersion": 2,
        "name": "test-plugin",
        "version": "0.1.0",
        "linux-x86_64-musl": { "reference": "./musl.zip", "checksum": "b" }
      }"#
        .as_bytes(),
    )
    .unwrap();
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch("x86_64");
    environment.mk_dir_all("/lib64").unwrap();
    environment.write_file("/lib64/ld-linux-x86-64.so.2", "").unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./musl.zip");
  }

  #[test]
  fn prefers_native_build_over_x86_64_build_on_aarch64() {
    let plugin_file = parse_process_plugin_file(
      r#"{
        "schemaVersion": 2,
        "name": "test-plugin",
        "version": "0.1.0",
        "linux-x86_64": { "reference": "./x86_64-glibc.zip", "checksum": "a" },
        "linux-x86_64-musl": { "reference": "./x86_64-musl.zip", "checksum": "b" },
        "linux-aarch64-musl": { "reference": "./aarch64-musl.zip", "checksum": "c" }
      }"#
        .as_bytes(),
    )
    .unwrap();
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch("aarch64");
    environment.mk_dir_all("/lib").unwrap();
    environment.write_file("/lib/ld-linux-aarch64.so.1", "").unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./aarch64-musl.zip");
    environment.remove_file("/lib/ld-linux-aarch64.so.1").unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./aarch64-musl.zip");
    environment.set_os("linux-musl");
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./aarch64-musl.zip");

    // the x86_64 build when there isn't one for aarch64, which is musl without glibc's dynamic loader
    let plugin_file = parse_process_plugin_file(
      r#"{
        "schemaVersion": 2,
        "name": "test-plugin",
        "version": "0.1.0",
        "linux-x86_64": { "reference": "./x86_64-glibc.zip", "checksum": "a" },
        "linux-x86_64-musl": { "reference": "./x86_64-musl.zip", "checksum": "b" }
      }"#
        .as_bytes(),
    )
    .unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./x86_64-musl.zip");
    environment.set_os("linux");
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./x86_64-musl.zip");
    environment.write_file("/lib/ld-linux-aarch64.so.1", "").unwrap();
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./x86_64-glibc.zip");
  }

  #[test]
  fn falls_back_to_glibc_build_without_glibc_dynamic_loader() {
    let plugin_file = parse_process_plugin_file(
      r#"{
        "schemaVersion": 2,
        "name": "test-plugin",
        "version": "0.1.0",
        "linux-x86_64": { "reference": "./glibc.zip", "checksum": "a" }
      }"#
        .as_bytes(),
    )
    .unwrap();
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch("x86_64");
    // it may still run (ex. it's statically linked), and otherwise the error
    // when starting it explains the missing dynamic loader
    assert_eq!(get_os_path(&plugin_file, &environment).unwrap().reference, "./glibc.zip");
  }

  #[test]
  fn falls_back_to_any_build() {
    let plugin_file = parse_process_plugin_file(
      r#"{
        "schemaVersion": 2,
        "name": "test-plugin",
        "version": "0.1.0",
        "windows-x86_64": { "reference": "./windows.zip", "checksum": "a" },
        "any": { "reference": "./any.zip", "checksum": "b", "command": ["node", "./main.mjs"] }
      }"#
        .as_bytes(),
    )
    .unwrap();
    let environment = crate::environment::TestEnvironment::new();
    for (os, arch, expected) in [
      ("windows", "x86_64", "./windows.zip"),
      // the x86_64 build is preferred over the one for any platform
      ("windows", "aarch64", "./windows.zip"),
      ("macos", "aarch64", "./any.zip"),
      ("linux", "riscv64", "./any.zip"),
      ("unknown-os", "x86_64", "./any.zip"),
    ] {
      environment.set_os(os);
      environment.set_cpu_arch(arch);
      let path = get_os_path(&plugin_file, &environment).unwrap();
      assert_eq!(path.reference, expected, "{os} {arch}");
    }
    let path = get_os_path(&plugin_file, &environment).unwrap();
    assert_eq!(path.command.as_deref(), Some(["node".to_string(), "./main.mjs".to_string()].as_slice()));

    // still errors without one
    let plugin_file = parse_process_plugin_file(r#"{ "schemaVersion": 2, "name": "test-plugin", "version": "0.1.0" }"#.as_bytes()).unwrap();
    assert_eq!(
      get_os_path(&plugin_file, &environment).err().unwrap().to_string(),
      "Unsupported operating system: unknown-os"
    );
  }

  #[test]
  fn resolves_manifest_command() {
    let plugin_dir = Path::new("/cache/plugins/abc");
    let command = ProcessPluginCommand::from_manifest_command(plugin_dir, &["node".to_string(), "./dist/main.mjs".to_string(), "--flag".to_string()]);
    assert_eq!(command.executable_file_path, PathBuf::from("node"));
    // it's started in the plugin's directory rather than where dprint runs
    assert_eq!(command.current_dir.as_deref(), Some(plugin_dir));
    assert_eq!(
      command.args,
      vec![plugin_dir.join("dist/main.mjs").to_string_lossy().into_owned(), "--flag".to_string()]
    );

    let command = ProcessPluginCommand::from_manifest_command(plugin_dir, &["./run".to_string()]);
    assert_eq!(command.executable_file_path, plugin_dir.join("run"));
    assert!(command.args.is_empty());
  }

  fn get_invalid_command_item_cases() -> Vec<(serde_json::Value, &'static str, String)> {
    let executable_reason = "The executable must be a name that's looked up on the path (ex. `node`) or a path in the zip file that starts with `./`.";
    let path_reason = "A path that starts with `./` must be a file in the zip file.";
    [
      // relative to the working directory or absolute
      (serde_json::json!(["dist/run"]), "dist/run", executable_reason),
      (serde_json::json!([".\\run.exe"]), ".\\run.exe", executable_reason),
      (serde_json::json!(["/usr/bin/node"]), "/usr/bin/node", executable_reason),
      (serde_json::json!(["C:node"]), "C:node", executable_reason),
      // outside the zip file
      (serde_json::json!(["node", "./../other/main.mjs"]), "./../other/main.mjs", path_reason),
      (serde_json::json!(["./a/..\\..\\run"]), "./a/..\\..\\run", path_reason),
      (serde_json::json!(["node", ".//etc/main.mjs"]), ".//etc/main.mjs", path_reason),
      (serde_json::json!(["node", "./C:/main.mjs"]), "./C:/main.mjs", path_reason),
      (serde_json::json!(["node", "./"]), "./", path_reason),
      (serde_json::json!(["node", ""]), "", "Items can't be empty."),
    ]
    .into_iter()
    .map(|(command, item, reason)| {
      (
        command,
        "Invalid item '",
        format!("{item}' in the command of the process plugin's manifest file for './test-process-plugin.zip'. {reason}"),
      )
    })
    .collect()
  }

  #[tokio::test]
  async fn errors_for_invalid_command() {
    let zip_checksum = &*crate::test_helpers::PROCESS_PLUGIN_ZIP_CHECKSUM;
    // the staging directory's name is random, so only the start and end are compared
    for (command, expected_start, expected_end) in [
      (
        serde_json::json!([]),
        "The command in the process plugin's manifest file for './test-process-plugin.zip' was empty.",
        " It must start with the executable to run.".to_string(),
      ),
      (
        serde_json::json!(["node", "./missing.mjs"]),
        "Plugin zip file did not contain the file at ",
        format!(
          "{}missing.mjs that's in the command of the process plugin's manifest file.",
          std::path::MAIN_SEPARATOR
        ),
      ),
    ]
    .into_iter()
    .chain(get_invalid_command_item_cases())
    {
      let environment = crate::environment::TestEnvironment::new();
      environment.add_remote_file_bytes(
        "https://plugins.dprint.dev/test-process-plugin.zip",
        crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES.clone(),
      );
      let plugin_json = serde_json::json!({
        "schemaVersion": 2,
        "name": "test-process-plugin",
        "version": "0.1.0",
        "any": { "reference": "./test-process-plugin.zip", "checksum": zip_checksum, "command": command },
      })
      .to_string();
      let err = setup_process_plugin(
        &PathSource::new_remote_from_str("https://plugins.dprint.dev/test-process.json"),
        plugin_json.as_bytes(),
        None,
        false,
        &SetupPluginDest {
          wasm_file_path: PathBuf::from("/dest.wasm"),
          process_dir_path: PathBuf::from("/dest"),
        },
        &Downloader::for_testing(&environment),
      )
      .await
      .err()
      .unwrap();
      let err = err.to_string();
      assert!(err.starts_with(expected_start) && err.ends_with(&expected_end), "{err}");
      assert!(!environment.path_exists("/dest"));
      // the progress of extracting the zip file
      environment.take_stderr_messages();
    }
  }
}
