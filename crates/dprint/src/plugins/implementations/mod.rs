mod process;
mod public;
mod wasm;

pub use public::*;
pub use wasm::ThreadWasmPlugin;
pub use wasm::WASM_CACHE_VERSION;
pub use wasm::WASM_PLUGIN_THREAD_STACK_SIZE;
pub use wasm::WasmError;
pub use wasm::WasmModuleCreator;
pub use wasm::WasmPlugin;
pub use wasm::compile as compile_wasm;
pub use wasm::precompile_compatibility_hash as wasm_precompile_compatibility_hash;

pub use process::GetOsPathError;
pub use process::LocalManifestExecutable;
pub use process::ParseProcessPluginFileError;
pub use process::get_local_manifest_executable;
pub use process::get_local_manifest_unpinned_file;
pub use process::get_os_path as get_process_plugin_os_path;
pub use process::get_process_plugin_platform;
pub use process::is_manifest_reference_pinned;
pub use process::parse_process_plugin_file;

#[cfg(test)]
mod test {
  use crate::utils::Downloader;
  use std::path::PathBuf;
  use std::rc::Rc;
  use std::sync::Arc;
  use std::time::Duration;

  use dprint_core::plugins::FormatConfigId;
  use dprint_core::plugins::HostFormatRequest;
  use tokio_util::sync::CancellationToken;

  use crate::configuration::resolve_config;
  use crate::environment::TestEnvironmentBuilder;
  use crate::options::ResolveOptions;
  use crate::plugins::FormatConfig;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::resolution::PluginWithConfig;
  use crate::resolution::PluginWithConfigOptions;
  use crate::resolution::PluginsScope;

  #[test]
  fn should_support_host_format_cancellation() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
        let resolver = Rc::new(PluginResolver::new(environment.clone(), plugin_cache, Default::default()));
        let options = ResolveOptions::empty();
        let config = Rc::new(resolve_config(&options, &Downloader::for_testing(&environment)).await.unwrap());
        let plugins = resolver.resolve_plugins(config.plugins.clone()).await.unwrap();
        assert_eq!(
          plugins.iter().map(|p| &p.info().name).collect::<Vec<_>>(),
          vec!["test-plugin", "test-process-plugin"]
        );
        let mut plugins_with_config = Vec::with_capacity(plugins.len());
        for plugin in plugins {
          let format_config = Arc::new(FormatConfig {
            id: FormatConfigId::from_raw(1),
            global: Default::default(),
            plugin: Default::default(),
          });
          let instance = plugin.initialize().await.unwrap();
          let file_matching = instance.file_matching_info(format_config.clone()).await.unwrap();
          let serialized_resolved_config = instance.resolved_config(format_config.clone()).await.unwrap();
          plugins_with_config.push(Rc::new(PluginWithConfig::new(
            plugin,
            PluginWithConfigOptions {
              associations: None,
              format_config,
              file_matching,
              overrides: Vec::new(),
              serialized_resolved_config,
            },
          )));
        }
        let scope = Rc::new(PluginsScope::new(environment.clone(), plugins_with_config, config, Vec::new()).unwrap());
        let token = Arc::new(CancellationToken::new());
        dprint_core::async_runtime::spawn({
          let token = token.clone();
          async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            token.cancel();
          }
        });
        let result = scope
          .format(HostFormatRequest {
            file_path: PathBuf::from("file.txt_ps"),
            // This should cause the process plugin to format with the
            // Wasm plugin which will then try to format with the process plugin
            // and finally it will wait for cancellation to occur
            file_bytes: "plugin: plugin: wait_cancellation".to_string().into_bytes(),
            range: None,
            override_config: Default::default(),
            token: token.clone(),
          })
          .await
          .unwrap();
        assert_eq!(result, None);
        resolver.clear_and_shutdown_initialized().await;
      }
    });
  }

  #[test]
  fn should_support_shutdown_during_indefinite_host_formatting() {
    // same as above test, but the cancellation token is never cancelled
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
        let resolver = Rc::new(PluginResolver::new(environment.clone(), plugin_cache, Default::default()));
        let options = ResolveOptions::empty();
        let config = Rc::new(resolve_config(&options, &Downloader::for_testing(&environment)).await.unwrap());
        let plugins = resolver.resolve_plugins(config.plugins.clone()).await.unwrap();
        assert_eq!(
          plugins.iter().map(|p| &p.info().name).collect::<Vec<_>>(),
          vec!["test-plugin", "test-process-plugin"]
        );
        let mut plugins_with_config = Vec::with_capacity(plugins.len());
        for plugin in plugins {
          let format_config = Arc::new(FormatConfig {
            id: FormatConfigId::from_raw(1),
            global: Default::default(),
            plugin: Default::default(),
          });
          let instance = plugin.initialize().await.unwrap();
          let file_matching = instance.file_matching_info(format_config.clone()).await.unwrap();
          let serialized_resolved_config = instance.resolved_config(format_config.clone()).await.unwrap();
          plugins_with_config.push(Rc::new(PluginWithConfig::new(
            plugin,
            PluginWithConfigOptions {
              associations: None,
              format_config,
              file_matching,
              overrides: Vec::new(),
              serialized_resolved_config,
            },
          )));
        }
        let scope = Rc::new(PluginsScope::new(environment.clone(), plugins_with_config, config, Vec::new()).unwrap());
        let token = Arc::new(CancellationToken::new());

        // start up a format that will hang forever
        dprint_core::async_runtime::spawn(async move {
          scope
            .format(HostFormatRequest {
              file_path: PathBuf::from("file.txt_ps"),
              // This should cause the process plugin to format with the
              // Wasm plugin which will then try to format with the process plugin
              // and then will hang forever
              file_bytes: "plugin: plugin: wait_cancellation".to_string().into_bytes(),
              range: None,
              override_config: Default::default(),
              token,
            })
            .await
            .unwrap();
        });

        // give it some time to start and hang
        tokio::time::sleep(Duration::from_millis(20)).await;
        resolver.clear_and_shutdown_initialized().await;
      }
    });
  }
}
