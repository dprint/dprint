#![deny(clippy::print_stderr)]
#![deny(clippy::print_stdout)]
#![deny(clippy::unused_async)]
#![cfg_attr(not(feature = "cli"), allow(dead_code, unused_imports, unused_macros))]

#[macro_use]
mod environment;

mod api;
#[cfg(feature = "cli")]
mod arg_parser;
mod cache;
#[cfg(feature = "cli")]
mod commands;
mod configuration;
mod env_settings;
mod format;
mod incremental;
mod options;
mod paths;
mod patterns;
mod plugins;
mod resolution;
#[cfg(feature = "cli")]
mod run_cli;
mod utils;

#[cfg(test)]
mod test_helpers;

pub use api::AsyncDprint;
pub use api::CHECK_FAILED_EXIT_CODE;
pub use api::CheckOptions;
pub use api::CheckSummary;
pub use api::ConfigIncrementalState;
pub use api::Dprint;
pub use api::DprintBuilder;
pub use api::DprintError;
pub use api::DprintErrorKind;
pub use api::EditorInfo;
pub use api::EditorPluginInfo;
pub use api::FileFormatTime;
pub use api::FilePatterns;
pub use api::FormatOptions;
pub use api::FormatSummary;
pub use api::FormatTextOptions;
pub use api::FormatTextResult;
pub use api::FormattedFile;
pub use api::FormattedFileEvent;
pub use api::IncrementalState;
pub use api::InstallPluginsOptions;
pub use api::InstallPluginsSummary;
pub use api::InstalledPlugin;
pub use api::LicensesInfo;
pub use api::OnFormattedFile;
pub use api::OnUnformattedFile;
pub use api::OutputFilePathsOptions;
pub use api::OutputFormatTimesOptions;
pub use api::OutputResolvedConfigOptions;
pub use api::PluginIncrementalState;
pub use api::PluginLicense;
pub use api::ResolvedConfigOutput;
pub use api::UnformattedFile;
pub use api::UnformattedFileEvent;
pub use api::render_diff;
pub use dprint_core;
pub use incremental::IncrementalMode;
pub use options::ConfigDiscovery;
pub use options::DiffFormat;
pub use options::FileLineRanges;
pub use options::LineRange;
pub use options::ReloadArg as ReloadOptions;
pub use plugins::CustomPlugin;
pub use utils::LogLevel;
pub use utils::OutputSink;

/// Internal CLI entrypoint helpers used by the `dprint` binary target.
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod cli {
  use std::io::Write;
  use std::rc::Rc;
  use std::sync::Arc;

  use crate::arg_parser;
  use crate::env_settings::EnvSettings;
  use crate::environment::RealEnvironment;
  use crate::environment::RealEnvironmentOptions;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::plugins::PluginResolverOptions;
  use crate::plugins::WASM_PLUGIN_THREAD_STACK_SIZE;
  use crate::run_cli::AppError;
  use crate::run_cli::run_cli;
  use crate::utils::Downloader;
  use crate::utils::LogLevel;
  use crate::utils::RealStdInReader;

  /// Runs the dprint CLI binary with process arguments and exits on failure.
  pub fn main() {
    dprint_core::plugins::process::setup_exit_process_panic_hook();
    // wasm plugins run on blocking threads and execute wasm on the native stack,
    // so give blocking threads a stack large enough (see WASM_PLUGIN_THREAD_STACK_SIZE).
    let rt = tokio::runtime::Builder::new_current_thread()
      .enable_io()
      .enable_time()
      .thread_stack_size(WASM_PLUGIN_THREAD_STACK_SIZE)
      .build()
      .unwrap();
    rt.block_on(async move {
      match run().await {
        Ok(had_write_error) => {
          if had_write_error {
            std::process::exit(1);
          }
        }
        Err((err, log_level)) => {
          if log_level != LogLevel::Silent {
            let result = err.to_string();
            if !result.is_empty() {
              // ignore an error because there's nowhere left to report it
              let _ = writeln!(std::io::stderr(), "{}", result);
            }
          }
          std::process::exit(err.exit_code);
        }
      }
    });
  }

  async fn run() -> Result<bool, (AppError, LogLevel)> {
    let env_settings = Arc::new(EnvSettings::new(|name| std::env::var_os(name)));
    let args = arg_parser::parse_args(std::env::args().collect(), RealStdInReader, env_settings.clone()).map_err(|err| (err.into(), LogLevel::Info))?;

    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: args.log_level,
      is_stdout_machine_readable: args.is_stdout_machine_readable(),
      closed_stdout_exit_code: args.closed_stdout_exit_code(),
      ..Default::default()
    })
    .map_err(|err| (err.into(), args.log_level))?;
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

    let result = run_cli(&args, &environment, &plugin_resolver).await;
    plugin_resolver.clear_and_shutdown_initialized().await;
    let had_write_error = environment.had_write_error();
    if result.is_ok() && matches!(args.sub_command, arg_parser::SubCommand::EditorService(_)) {
      // Exit the process instead of returning. The editor service reads stdin on a
      // blocking task that stays parked in a read while the editor keeps the pipe
      // open and dropping the tokio runtime waits for that task, so returning would
      // keep the process alive until the editor closes stdin.
      std::process::exit(if had_write_error { 1 } else { 0 });
    }
    result.map(|()| had_write_error).map_err(|err| (err, args.log_level))
  }
}
