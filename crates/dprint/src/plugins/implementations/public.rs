use anyhow::Result;
use anyhow::anyhow;
use std::path::PathBuf;

use super::WasmModuleCreator;
use super::process;
use super::wasm;
use crate::environment::Environment;
use crate::plugins::Plugin;
use crate::plugins::PluginCache;
use crate::plugins::PluginCacheItem;
use crate::plugins::PluginDownloads;
use crate::plugins::PluginSourceReference;
use crate::plugins::ReceivedPluginInfo;
use crate::plugins::unusable_plugin_error;
use crate::utils::PathSource;
use crate::utils::PluginKind;

pub struct SetupPluginResult {
  pub file_path: PathBuf,
  pub plugin_info: ReceivedPluginInfo,
  /// For process plugins, the executable's path relative to its extract dir.
  /// Stored in the cache meta so the file path can be re-derived on a hit
  /// without re-extracting. `None` for wasm plugins and for process plugins
  /// whose executable is run in place from the npm cache.
  pub executable_sub_path: Option<String>,
}

/// Where a freshly set-up plugin's artifact should be written. Both paths are
/// derived from the plugin's cache hash so the layout stays flat — wasm plugins
/// write a single file and never need a per-plugin directory.
pub struct SetupPluginDest {
  /// File to write the compiled module to (wasm plugins).
  pub wasm_file_path: PathBuf,
  /// Directory to extract into (process plugins).
  pub process_dir_path: PathBuf,
}

/// Inputs to [`setup_plugin`] (everything but the environment).
pub struct SetupPluginOptions<'a> {
  /// The plugin's source, post-redirect, so process plugins can resolve
  /// relative paths in their manifest.
  pub resolved_source: &'a PathSource,
  pub file_bytes: Vec<u8>,
  pub plugin_kind: PluginKind,
  pub pre_resolved_executable: Option<crate::plugins::npm_resolution::PreResolvedProcessPluginExecutable>,
  pub dest: &'a SetupPluginDest,
  /// Whether the executable of a process plugin may be downloaded.
  pub downloads: PluginDownloads,
}

pub async fn setup_plugin<TEnvironment: Environment>(options: SetupPluginOptions<'_>, environment: &TEnvironment) -> Result<SetupPluginResult> {
  let SetupPluginOptions {
    resolved_source,
    file_bytes,
    plugin_kind,
    pre_resolved_executable,
    dest,
    downloads,
  } = options;
  match plugin_kind {
    PluginKind::Wasm => wasm::setup_wasm_plugin(resolved_source, file_bytes, &dest.wasm_file_path, environment).await,
    PluginKind::Process => {
      process::setup_process_plugin(
        resolved_source,
        &file_bytes,
        pre_resolved_executable,
        &dest.process_dir_path,
        downloads,
        environment,
      )
      .await
    }
  }
}

pub struct CreatedPlugin {
  pub plugin: Box<dyn Plugin>,
  /// Whether this process set the plugin up instead of it already being in
  /// the cache.
  pub was_set_up: bool,
}

pub async fn create_plugin<TEnvironment: Environment>(
  plugin_cache: &PluginCache<TEnvironment>,
  environment: TEnvironment,
  plugin_reference: &PluginSourceReference,
  wasm_module_creator: &WasmModuleCreator,
) -> Result<CreatedPlugin> {
  let cache_item = match plugin_cache.get_plugin_cache_item(plugin_reference).await {
    Ok(cache_item) => cache_item,
    Err(err) if !plugin_cache.can_set_up_again(plugin_reference) => return Err(err),
    Err(err) => {
      log_debug!(
        environment,
        "Error getting plugin from cache. Forgetting from cache and retrying. Message: {}",
        err.to_string()
      );

      // forget and try again
      plugin_cache.forget_and_recreate(plugin_reference).await?
    }
  };

  match cache_item.plugin_kind {
    PluginKind::Wasm => {
      // The cached compiled module can fail to read or deserialize (ex. it was
      // compiled for a CPU with different features, or by a different
      // wasm engine/rustc version, or the cache file is corrupt). When that happens,
      // forget the cache, recompile from source, and try once more.
      let (plugin, was_set_up) = match create_wasm_plugin(&environment, &cache_item, wasm_module_creator).await {
        Ok(plugin) => (plugin, cache_item.was_set_up),
        Err(err) if !plugin_cache.can_set_up_again(plugin_reference) => return Err(unusable_plugin_error(err)),
        Err(err) => {
          log_debug!(
            environment,
            "Error loading Wasm plugin from cache. Forgetting from cache and retrying. Message: {:#}",
            err
          );

          // forget and try again
          let cache_item = plugin_cache.forget_and_recreate(plugin_reference).await?;
          (create_wasm_plugin(&environment, &cache_item, wasm_module_creator).await?, cache_item.was_set_up)
        }
      };
      Ok(CreatedPlugin {
        plugin: Box::new(plugin),
        was_set_up,
      })
    }
    PluginKind::Process => {
      let cache_item = if !environment.path_exists(&cache_item.file_path) {
        if !plugin_cache.can_set_up_again(plugin_reference) {
          return Err(unusable_plugin_error(anyhow!("Could not find {}", cache_item.file_path.display())));
        }
        log_debug!(
          environment,
          "Could not find process plugin at {}. Forgetting from cache and retrying.",
          cache_item.file_path.display()
        );

        // forget and try again
        plugin_cache.forget_and_recreate(plugin_reference).await?
      } else {
        cache_item
      };

      let executable_path = super::process::get_test_safe_executable_path(&cache_item.info.version, cache_item.file_path, &environment);
      Ok(CreatedPlugin {
        plugin: Box::new(process::ProcessPlugin::new(environment, executable_path, cache_item.info)),
        was_set_up: cache_item.was_set_up,
      })
    }
  }
}

/// Reads the cached compiled Wasm module and loads it, verifying it can run on
/// this machine. Returns an error when the cache is unreadable or the module
/// can't be loaded so the caller can recompile from source.
async fn create_wasm_plugin<TEnvironment: Environment>(
  environment: &TEnvironment,
  cache_item: &PluginCacheItem,
  wasm_module_creator: &WasmModuleCreator,
) -> Result<wasm::WasmPlugin<TEnvironment>> {
  // do this on a blocking thread so that the plugins get loaded in parallel
  dprint_core::async_runtime::spawn_blocking({
    let environment = environment.clone();
    let file_path = cache_item.file_path.clone();
    let plugin_info = cache_item.info.clone();
    let wasm_module_creator = wasm_module_creator.clone();
    move || {
      // memory mapping the file is much faster than reading it, but only do
      // it on unix because Windows doesn't allow replacing or deleting a
      // mapped file, which would prevent recompiling the plugin or clearing
      // the cache while another dprint process has the plugin loaded
      let read_module = || wasm_module_creator.create_from_serialized(&environment.read_file_bytes(&file_path)?);
      let module = if cfg!(unix) && environment.is_real() {
        match wasm_module_creator.create_from_serialized_file(&file_path) {
          Ok(module) => module,
          Err(err) => {
            // mapping the file doesn't work in some environments (ex. a cache
            // directory on a file system mounted with noexec)
            log_debug!(environment, "Failed memory mapping {}. Reading it instead. {:#}", file_path.display(), err);
            read_module()?
          }
        }
      } else {
        read_module()?
      };
      wasm::WasmPlugin::new(module, plugin_info, environment)
    }
  })
  .await?
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironment;
  use crate::test_helpers::WASM_PLUGIN_BYTES;

  // https://github.com/dprint/dprint/issues/734
  #[tokio::test]
  async fn should_recompile_when_cached_wasm_module_fails_to_load() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://plugins.dprint.dev/test.wasm", WASM_PLUGIN_BYTES);
    let plugin_cache = PluginCache::new(environment.clone());
    let wasm_module_creator = WasmModuleCreator::default();
    let plugin_reference = PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test.wasm");

    // populate the cache (compiles the plugin)
    let cache_item = plugin_cache.get_plugin_cache_item(&plugin_reference).await.unwrap();
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling https://plugins.dprint.dev/test.wasm"]);

    // corrupt the cached compiled module so it can't be deserialized/instantiated
    environment.write_file_bytes(&cache_item.file_path, b"corrupt").unwrap();

    // creating the plugin should recompile from source instead of failing
    let created = create_plugin(&plugin_cache, environment.clone(), &plugin_reference, &wasm_module_creator)
      .await
      .unwrap();
    assert_eq!(created.plugin.info().name, "test-plugin");
    assert!(created.was_set_up);
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling https://plugins.dprint.dev/test.wasm"]);
  }
}
