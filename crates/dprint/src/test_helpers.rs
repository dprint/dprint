#[cfg(feature = "cli")]
use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
#[cfg(feature = "cli")]
use std::rc::Rc;

use deno_terminal::colors;
use once_cell::sync::Lazy;
#[cfg(feature = "cli")]
use thiserror::Error;

#[cfg(feature = "cli")]
use crate::arg_parser::parse_args;
#[cfg(feature = "cli")]
use crate::env_settings::EnvSettings;
use crate::environment::Environment;
use crate::environment::TestEnvironment;
#[cfg(feature = "cli")]
use crate::plugins::PluginCache;
#[cfg(feature = "cli")]
use crate::plugins::PluginResolver;
#[cfg(feature = "cli")]
use crate::plugins::PluginResolverOptions;
#[cfg(feature = "cli")]
use crate::run_cli::AppError;
#[cfg(feature = "cli")]
use crate::run_cli::run_cli;
#[cfg(feature = "cli")]
use crate::utils::Downloader;
#[cfg(feature = "cli")]
use crate::utils::TestStdInReader;

// macro lifted from Deno's codebase
#[macro_export]
macro_rules! assert_contains {
  ($string:expr, $($test:expr),+ $(,)?) => {
    let string = &$string;
    if !($(string.contains($test))||+) {
      panic!("{:?} does not contain any of {:?}", string, [$($test),+]);
    }
  }
}

// this file should automatically be built when building the workspace
pub static TEST_PROCESS_PLUGIN_PATH: Lazy<PathBuf> = Lazy::new(|| {
  let exe_name = if cfg!(windows) { "test-process-plugin.exe" } else { "test-process-plugin" };
  let profile_name = if cfg!(debug_assertions) { "debug" } else { "release" };
  let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
  assert!(target_dir.exists());
  let file_path = target_dir.join(target_dir.join(env!("TARGET"))).join(profile_name).join(exe_name);
  let file_path = if file_path.exists() {
    file_path
  } else {
    target_dir.join(profile_name).join(exe_name)
  };
  std::fs::canonicalize(&file_path).unwrap_or_else(|err| {
    panic!(
      "Maybe run `cargo build` in the root of the repository?\n\nCould not canonicalize {}: {:#}",
      file_path.display(),
      err
    )
  })
});

// Regenerate this by running `./rebuild.sh` in /crates/test-plugin
pub static WASM_PLUGIN_BYTES: &'static [u8] = include_bytes!("../../test-plugin/test_plugin.wasm"); // 0.2.0
/// This is an old v3 interface Wasm plugin at 0.1.0
pub static WASM_PLUGIN_0_1_0_BYTES: &'static [u8] = include_bytes!("../../test-plugin/test_plugin_0_1_0.wasm");
// cache these so it only has to be done once across all tests
pub static PROCESS_PLUGIN_ZIP_BYTES: Lazy<Vec<u8>> = Lazy::new(|| {
  let buf: Vec<u8> = Vec::new();
  let w = std::io::Cursor::new(buf);
  let mut zip = zip::ZipWriter::new(w);
  let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
  zip
    .start_file(
      if cfg!(target_os = "windows") {
        "test-process-plugin.exe"
      } else {
        "test-process-plugin"
      },
      options,
    )
    .unwrap();
  let file_bytes = std::fs::read(&*TEST_PROCESS_PLUGIN_PATH).unwrap();
  zip.write_all(&file_bytes).unwrap();
  zip.finish().unwrap().into_inner()
});
pub static PROCESS_PLUGIN_ZIP_CHECKSUM: Lazy<String> = Lazy::new(|| crate::utils::get_sha256_checksum(&PROCESS_PLUGIN_ZIP_BYTES));

/// Raw bytes of the test process plugin executable — used by tests that
/// stuff it into a per-platform npm tarball for the `pre_resolved_executable`
/// path (npm-installed process plugins ship the executable inside the
/// tarball; dprint extracts the full tarball at setup time).
pub static PROCESS_PLUGIN_BINARY_BYTES: Lazy<Vec<u8>> = Lazy::new(|| std::fs::read(&*TEST_PROCESS_PLUGIN_PATH).unwrap());

/// Has the editors run process plugins without the user approving them,
/// which is for the tests that aren't about approving them.
pub fn allow_process_plugins_in_editors(environment: &TestEnvironment) {
  let file_path = crate::configuration::get_settings_file_path(environment).unwrap();
  // macOS only uses this directory when it's already there
  environment.mk_dir_all(file_path.parent().unwrap()).unwrap();
  environment.write_file(&file_path, r#"{ "editor": { "allowProcessPlugins": true } }"#).unwrap();
}

/// Filename that a per-platform npm package would ship for the test process
/// plugin's executable (`test-process-plugin.exe` on Windows, otherwise
/// `test-process-plugin`).
pub fn process_plugin_binary_filename() -> &'static str {
  if cfg!(target_os = "windows") {
    "test-process-plugin.exe"
  } else {
    "test-process-plugin"
  }
}

/// Builds a gzipped tar with the given (path, contents) entries. Paths must
/// share a single top-level directory (npm tarballs always wrap under `package/`).
pub fn create_test_npm_tarball(files: &[(&str, &[u8])]) -> Vec<u8> {
  let with_mode: Vec<_> = files.iter().map(|(p, c)| (*p, *c, 0o644u32)).collect();
  create_test_npm_tarball_with_modes(&with_mode)
}

/// Like `create_test_npm_tarball` but each entry carries its own unix mode.
pub fn create_test_npm_tarball_with_modes(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
  build_tarball(files, |header, path| header.set_path(path).unwrap())
}

/// Like `create_test_npm_tarball` but writes path bytes directly, bypassing
/// the tar crate's `..` rejection in `set_path`. For exercising defenses
/// against malicious tarballs.
pub fn create_test_npm_tarball_raw_paths(files: &[(&str, &[u8])]) -> Vec<u8> {
  let with_mode: Vec<_> = files.iter().map(|(p, c)| (*p, *c, 0o644u32)).collect();
  build_tarball(&with_mode, |header, path| {
    let bytes = path.as_bytes();
    let name = &mut header.as_old_mut().name;
    if bytes.len() > name.len() {
      panic!(
        "raw tar path is too long for the legacy tar header name field: {} bytes > {} bytes: {}",
        bytes.len(),
        name.len(),
        path
      );
    }
    name.fill(0);
    name[..bytes.len()].copy_from_slice(bytes);
  })
}

fn build_tarball(files: &[(&str, &[u8], u32)], mut set_name: impl FnMut(&mut tar::Header, &str)) -> Vec<u8> {
  use flate2::Compression;
  use flate2::write::GzEncoder;

  let mut tar_builder = tar::Builder::new(Vec::new());
  for (path, contents, mode) in files {
    let mut header = tar::Header::new_gnu();
    set_name(&mut header, path);
    header.set_size(contents.len() as u64);
    header.set_mode(*mode);
    header.set_cksum();
    tar_builder.append(&header, *contents).unwrap();
  }
  let tar_bytes = tar_builder.into_inner().unwrap();

  let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
  std::io::Write::write_all(&mut encoder, &tar_bytes).unwrap();
  encoder.finish().unwrap()
}

#[cfg(feature = "cli")]
#[derive(Debug, Error)]
#[error("{inner:#}")]
pub struct TestAppError {
  asserted_exit_code: RefCell<bool>,
  inner: AppError,
}

#[cfg(feature = "cli")]
impl TestAppError {
  #[track_caller]
  pub fn assert_exit_code(&self, exit_code: i32) {
    self.asserted_exit_code.replace(true);
    assert_eq!(self.inner.exit_code, exit_code);
  }
}

#[cfg(feature = "cli")]
impl From<AppError> for TestAppError {
  fn from(inner: AppError) -> Self {
    Self {
      asserted_exit_code: Default::default(),
      inner,
    }
  }
}

#[cfg(feature = "cli")]
impl Drop for TestAppError {
  fn drop(&mut self) {
    if std::thread::panicking() || self.inner.exit_code <= 1 {
      return;
    }
    if !self.asserted_exit_code.borrow().clone() {
      panic!("Exit code must be asserted. Was: {}", self.inner.exit_code);
    }
  }
}

#[cfg(feature = "cli")]
pub fn run_test_cli(args: Vec<&str>, environment: &TestEnvironment) -> Result<(), TestAppError> {
  run_test_cli_with_stdin(args, environment, TestStdInReader::default())
}

#[cfg(feature = "cli")]
pub fn run_test_cli_with_stdin(args: Vec<&str>, environment: &TestEnvironment, stdin_reader: TestStdInReader) -> Result<(), TestAppError> {
  let mut args: Vec<String> = args.into_iter().map(String::from).collect();
  args.insert(0, String::from(""));
  let env_settings = EnvSettings::for_testing(environment);
  let args = parse_args(args, stdin_reader, env_settings.clone()).map_err(|err| Into::<AppError>::into(err))?;
  let plugin_cache = PluginCache::new(Downloader::new(environment.clone(), env_settings));
  let plugin_resolver = Rc::new(PluginResolver::new(
    environment.clone(),
    plugin_cache,
    PluginResolverOptions {
      reload_plugins: args.reload.plugins,
      auto_install: args.auto_install().plugins,
      ..Default::default()
    },
  ));
  environment.set_stdout_machine_readable(args.is_stdout_machine_readable());
  environment.set_log_level(args.log_level);

  environment.run_in_runtime({
    let environment = environment.clone();
    async move {
      let result = run_cli(&args, &environment, &plugin_resolver).await;
      plugin_resolver.clear_and_shutdown_initialized().await;
      Ok(result?)
    }
  })
}

pub fn get_test_wasm_plugin_checksum() -> String {
  crate::utils::get_sha256_checksum(WASM_PLUGIN_BYTES)
}

pub struct TestProcessPluginFile(String);

impl Default for TestProcessPluginFile {
  fn default() -> Self {
    TestProcessPluginFileBuilder::default().build()
  }
}

impl TestProcessPluginFile {
  pub fn checksum(&self) -> String {
    crate::utils::get_sha256_checksum(self.0.as_bytes())
  }

  pub fn text(&self) -> &str {
    self.0.as_ref()
  }
}

#[derive(Default)]
pub struct TestProcessPluginFileBuilder {
  schema_version: Option<u32>,
  name: Option<String>,
  version: Option<String>,
  zip_checksum: Option<String>,
}

impl TestProcessPluginFileBuilder {
  #[allow(unused)]
  pub fn schema_version(mut self, schema_version: u32) -> Self {
    self.schema_version = Some(schema_version);
    self
  }

  #[allow(unused)]
  pub fn name(mut self, name: &str) -> Self {
    self.name = Some(name.to_string());
    self
  }

  pub fn version(mut self, version: &str) -> Self {
    self.version = Some(version.to_string());
    self
  }

  pub fn zip_checksum(mut self, zip_checksum: &str) -> Self {
    self.zip_checksum = Some(zip_checksum.to_string());
    self
  }

  pub fn build(self) -> TestProcessPluginFile {
    TestProcessPluginFile(format!(
      r#"{{
  "schemaVersion": {0},
  "name": "{1}",
  "version": "{2}",
  "windows-x86_64": {{
      "reference": "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      "checksum": "{3}"
  }},
  "windows-aarch64": {{
      "reference": "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      "checksum": "{3}"
  }},
  "linux-aarch64": {{
      "reference": "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      "checksum": "{3}"
  }},
  "linux-x86_64": {{
      "reference": "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      "checksum": "{3}"
  }},
  "darwin-x86_64": {{
      "reference": "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      "checksum": "{3}"
  }},
  "darwin-aarch64": {{
      "reference": "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      "checksum": "{3}"
  }}
  }}"#,
      self.schema_version.unwrap_or(2),
      self.name.unwrap_or("test-process-plugin".to_string()),
      self.version.unwrap_or("0.1.0".to_string()),
      self.zip_checksum.unwrap_or(PROCESS_PLUGIN_ZIP_CHECKSUM.to_string())
    ))
  }
}

pub fn get_singular_formatted_text() -> String {
  format!("Formatted {} file.", colors::bold("1"))
}

pub fn get_plural_formatted_text(count: usize) -> String {
  format!("Formatted {} files.", colors::bold(count.to_string()))
}

pub fn get_singular_check_text() -> String {
  format!("Found {} not formatted file. Run {} to fix.", colors::bold("1"), colors::bold("dprint fmt"))
}

pub fn get_plural_check_text(count: usize) -> String {
  format!(
    "Found {} not formatted files. Run {} to fix.",
    colors::bold(count.to_string()),
    colors::bold("dprint fmt")
  )
}

pub fn get_expected_help_text() -> &'static str {
  concat!(
    "dprint ",
    env!("CARGO_PKG_VERSION"),
    r#"
Copyright 2019 by David Sherret

Auto-formats source code based on the specified plugins.

USAGE:
    dprint <SUBCOMMAND> [OPTIONS] [--] [files/directories/patterns]...

SUBCOMMANDS:
  init               Initializes a configuration file in the current directory, or adds plugins to an existing one.
  add                Adds a plugin to the configuration file.
  install            Installs the plugins in the configuration file, adding any provided plugins to it first.
  fmt                Formats the source files and writes the result to the file system.
  check              Checks for any files that haven't been formatted.
  config             Functionality related to the configuration file.
  file-paths         Prints the resolved file paths for the plugins based on the args and configuration.
  resolved-config    Prints the resolved configuration for the plugins based on the args and configuration.
  incremental-state  Prints the state used to determine whether the incremental cache would be invalidated.
  format-times       Prints the amount of time it takes to format each file. Use this for debugging.
  clear-cache        Deletes the plugin cache directory.
  upgrade            Upgrades the dprint executable.
  completions        Generate shell completions script for dprint
  license            Outputs the software license.
  lsp                Starts up a language server for formatting files.

More details at `dprint help <SUBCOMMAND>`

OPTIONS:
  -c, --config <config>             Path or url to JSON configuration file. Defaults to dprint.json(c) or .dprint.json(c) in current or ancestor directory when not provided.
      --config-discovery=<BOOLEAN>  Sets the config discovery mode. Set to `false` to completely disable, `ignore-descendants` to avoid finding config files in child directories, or `global` to only use the global config file.
      --plugins <urls/files>...     List of urls or file paths of plugins to use. This overrides what is specified in the config file.
      --reload[=<config|plugins>]   Checks for newer versions of remote configuration files and plugins instead of using the cached ones. Specify `config` or `plugins` to only check one of them.
  -L, --log-level <log-level>       Set log level [default: info] [possible values: debug, info, warn, error, silent]

ENVIRONMENT VARIABLES:
  DPRINT_MAX_THREADS   Limit the number of threads dprint uses for
                       formatting (ex. DPRINT_MAX_THREADS=4).
  DPRINT_GLOB_READ_THREADS
                       Number of threads used to read directories while
                       discovering files (ex. DPRINT_GLOB_READ_THREADS=8).
  DPRINT_CACHE_DIR     Directory to store the dprint cache. Note that this
                       directory may be periodically deleted by the CLI.
  DPRINT_INCREMENTAL   Sets the incremental mode. Possible values: "true"/"1",
                       "false"/"0", "content", and "metadata".
  DPRINT_NODE_MODULES_CACHE
                       Set to "0" to store the incremental cache in the dprint
                       cache directory instead of in the node_modules folder.
  DPRINT_CONFIG_DIR    Global config directory to store a global dprint.json file.
                       Defaults to the dprint sub folder in the system configuration
                       directory.
  DPRINT_CONFIG_DISCOVERY
                       Sets the config discovery mode. Set to "false"/"0" to disable
                       or "global" to always use the global config file.
  DPRINT_CERT          Load certificate authority from PEM encoded file.
  DPRINT_TLS_CA_STORE  Comma-separated list of order dependent certificate stores.
                       Possible values: "mozilla" and "system".
                       Defaults to "mozilla,system".
  DPRINT_IGNORE_CERTS  Unsafe way to get dprint to ignore certificates. Specify 1
                       to ignore all certificates or a comma separated list of specific
                       hosts to ignore (ex. dprint.dev,localhost,[::],127.0.0.1)
  DPRINT_EDITOR        Editor used for editing config files.
  DPRINT_GLOBAL_GITIGNORE
                       Set to "1" to also respect git's global excludes file
                       (core.excludesFile). Disabled by default.
  DPRINT_AUTO_INSTALL  Set to "0" to error instead of automatically installing
                       plugins and the remote configuration files in "extends".
                       Alternatively, set to a comma-separated list of what to
                       automatically install ("wasm" for Wasm plugins and "config"
                       for configuration files). Run `dprint install` to install
                       the rest.
  DPRINT_ALLOWED_HOSTS
                       Comma-separated list of the only hosts to connect to, which
                       needs to include the host of a proxy. Use a wildcard for
                       subdomains (ex. registry.npmjs.org,*.dprint.dev).
  HTTPS_PROXY          Proxy to use when downloading plugins or configuration
                       files (also supports HTTP_PROXY and NO_PROXY).
  NO_COLOR             Disables coloured output.
  FORCE_COLOR          Forces coloured output, even when NO_COLOR is set.

GETTING STARTED:
  1. Navigate to the root directory of a code repository.
  2. Run `dprint init` to create a dprint.json file in that directory.
  3. Modify configuration file if necessary.
  4. Run `dprint fmt` or `dprint check`.

EXAMPLES:
  Write formatted files to file system:

    dprint fmt

  Check for files that haven't been formatted:

    dprint check

  Specify path to config file other than the default:

    dprint fmt --config path/to/config/dprint.json

  Search for files using the specified paths or file patterns:

    dprint fmt "**/*.{ts,tsx,js,jsx,json}"
"#
  )
}
