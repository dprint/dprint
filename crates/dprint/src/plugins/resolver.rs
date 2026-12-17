use dprint_core::async_runtime::future;
use dprint_core::communication::IdGenerator;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatConfigId;
use dprint_core::plugins::error_to_string;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use super::CustomPlugins;
use super::InitializedPlugin;
use super::implementations::CreatePluginError;
use super::implementations::CreateWasmPluginError;
use super::implementations::WasmModuleCreator;
use super::implementations::create_plugin;
use crate::environment::Environment;
use crate::plugins::AUTO_INSTALL_ENV_VAR_NAME;
use crate::plugins::AutoInstallPlugins;
use crate::plugins::Plugin;
use crate::plugins::PluginCache;
use crate::plugins::PluginCacheError;
use crate::plugins::PluginSourceReference;
use crate::plugins::ReceivedPluginInfo;
use crate::plugins::ThreadWasmPlugin;
use crate::utils::AsyncCell;
use crate::utils::DownloadPolicy;
use crate::utils::Downloader;
use crate::utils::HostNotAllowedError;
use crate::utils::PathSource;
use crate::utils::UntrustedDownloadError;

#[derive(Debug, thiserror::Error)]
pub enum ResolvePluginError {
  #[error(transparent)]
  Join(#[from] tokio::task::JoinError),
  #[error(
    "Cannot reload plugin {display} because {AUTO_INSTALL_ENV_VAR_NAME} prevents installing it automatically. Run `dprint install --reload` to reload it."
  )]
  CannotReloadAutoInstall { display: String },
  #[error("Cannot reload plugin {display}")]
  CannotReloadHostNotAllowed {
    display: String,
    #[source]
    err: HostNotAllowedError,
  },
  #[error("Error forgetting plugin {display} from the cache to reload it")]
  ForgetForReload {
    display: String,
    #[source]
    err: PluginCacheError,
  },
  #[error("Error resolving plugin {display}")]
  ResolvePlugin {
    display: String,
    #[source]
    err: Box<CreatePluginError>,
  },
  #[error("Error resolving plugin {display} and forgetting from cache: {}\n{}", error_to_string(err.as_ref()), error_to_string(forget_err))]
  ResolveAndForget {
    display: String,
    err: Box<CreatePluginError>,
    forget_err: PluginCacheError,
  },
  #[error("Error initializing custom plugin")]
  CustomPlugin(#[from] CreateWasmPluginError),
}

impl ResolvePluginError {
  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self {
      Self::ForgetForReload { err, .. } => err.as_untrusted_download(),
      Self::ResolvePlugin { err, .. } => err.as_untrusted_download(),
      Self::ResolveAndForget { err, forget_err, .. } => err.as_untrusted_download().or_else(|| forget_err.as_untrusted_download()),
      Self::Join(_) | Self::CannotReloadAutoInstall { .. } | Self::CannotReloadHostNotAllowed { .. } | Self::CustomPlugin(_) => None,
    }
  }
}

pub struct PluginWrapper {
  plugin: Box<dyn Plugin>,
  initialized_plugin: AsyncCell<Rc<dyn InitializedPlugin>>,
  was_set_up: bool,
}

impl PluginWrapper {
  pub fn new(plugin: Box<dyn Plugin>) -> Self {
    Self {
      plugin,
      initialized_plugin: Default::default(),
      was_set_up: false,
    }
  }

  /// Whether this process set the plugin up (downloaded, compiled, or
  /// extracted it) instead of it already being in the cache.
  pub fn was_set_up(&self) -> bool {
    self.was_set_up
  }

  pub fn info(&self) -> &ReceivedPluginInfo {
    self.plugin.info()
  }

  pub fn is_process_plugin(&self) -> bool {
    self.plugin.is_process_plugin()
  }

  pub fn thread_plugin(&self) -> Option<Arc<ThreadWasmPlugin>> {
    self.plugin.thread_plugin()
  }

  pub async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>, dprint_core::plugins::FormatError> {
    self.initialized_plugin.get_or_try_init(|| self.plugin.initialize()).await.cloned()
  }

  pub async fn shutdown(&self) {
    if let Some(plugin) = self.initialized_plugin.get() {
      plugin.shutdown().await;
    }
  }
}

#[derive(Clone, Default)]
pub struct PluginResolverOptions {
  /// Whether to download remote plugins again instead of using the cached
  /// ones (`--reload`).
  pub reload_plugins: bool,
  /// The plugins that may be set up when they're not in the cache, erroring
  /// for the others (`DPRINT_AUTO_INSTALL`).
  pub auto_install: AutoInstallPlugins,
  /// Custom plugins supplied directly or registered for specific specifiers.
  pub(crate) custom_plugins: CustomPlugins,
}

pub struct PluginResolver<TEnvironment: Environment> {
  environment: TEnvironment,
  plugin_cache: PluginCache<TEnvironment>,
  memory_cache: RefCell<HashMap<PluginSourceReference, Rc<tokio::sync::OnceCell<Rc<PluginWrapper>>>>>,
  direct_plugins_cache: RefCell<Rc<tokio::sync::OnceCell<Vec<Rc<PluginWrapper>>>>>,
  wasm_module_creator: WasmModuleCreator,
  next_config_id: IdGenerator,
  options: PluginResolverOptions,
  /// The plugins downloaded again, so each is only reloaded once per process.
  reloaded: RefCell<HashSet<PluginSourceReference>>,
  /// The config keys of the process plugins warned about having untrusted
  /// configuration, so each is only warned about once per process.
  warned_untrusted_config_keys: RefCell<HashSet<String>>,
}

impl<TEnvironment: Environment> PluginResolver<TEnvironment> {
  pub fn new(environment: TEnvironment, plugin_cache: PluginCache<TEnvironment>, options: PluginResolverOptions) -> Self {
    PluginResolver {
      environment,
      plugin_cache: plugin_cache.with_auto_install(options.auto_install),
      memory_cache: Default::default(),
      direct_plugins_cache: RefCell::new(Rc::new(tokio::sync::OnceCell::new())),
      wasm_module_creator: Default::default(),
      next_config_id: Default::default(),
      options,
      reloaded: Default::default(),
      warned_untrusted_config_keys: Default::default(),
    }
  }

  pub fn has_direct_plugins(&self) -> bool {
    self.options.custom_plugins.has_direct()
  }

  pub fn overrides_config_plugins(&self) -> bool {
    self.options.custom_plugins.overrides_config_plugins()
  }

  pub async fn resolve_direct_plugins(&self) -> Result<Vec<Rc<PluginWrapper>>, ResolvePluginError> {
    if !self.has_direct_plugins() {
      return Ok(Vec::new());
    }
    let cell = self.direct_plugins_cache.borrow().clone();
    let plugins = cell
      .get_or_try_init(|| async {
        let mut resolved = Vec::with_capacity(self.options.custom_plugins.direct().len());
        for custom_plugin in self.options.custom_plugins.direct() {
          let plugin = custom_plugin.instantiate(self.environment.clone(), &self.wasm_module_creator).await?;
          resolved.push(Rc::new(PluginWrapper::new(plugin)));
        }
        Ok::<_, ResolvePluginError>(resolved)
      })
      .await?;
    Ok(plugins.clone())
  }

  pub fn downloader(&self) -> &Downloader<TEnvironment> {
    self.plugin_cache.downloader()
  }

  pub async fn shutdown_unused(&self, used_plugins: &[Rc<PluginWrapper>]) {
    let unused_plugins = {
      let mut memory_cache = self.memory_cache.borrow_mut();
      let unused_references = memory_cache
        .iter()
        .filter(|(_, cell)| cell.get().is_some_and(|plugin| !used_plugins.iter().any(|used| Rc::ptr_eq(used, plugin))))
        .map(|(reference, _)| reference.clone())
        .collect::<Vec<_>>();
      unused_references
        .into_iter()
        .filter_map(|reference| memory_cache.remove(&reference))
        .collect::<Vec<_>>()
    };
    let futures = unused_plugins.iter().filter_map(|plugin| plugin.get()).map(|plugin| plugin.shutdown());
    future::join_all(futures).await;
  }

  pub async fn clear_and_shutdown_initialized(&self) {
    let plugins = self.memory_cache.borrow_mut().drain().collect::<Vec<_>>();
    let direct_cell = std::mem::replace(&mut *self.direct_plugins_cache.borrow_mut(), Rc::new(tokio::sync::OnceCell::new()));
    let mut futures: Vec<_> = plugins.iter().filter_map(|p| p.1.get()).map(|p| p.shutdown()).collect();
    if let Some(direct_plugins) = direct_cell.get() {
      for plugin in direct_plugins {
        futures.push(plugin.shutdown());
      }
    }
    future::join_all(futures).await;
  }

  /// Gets whether to warn that the untrusted configuration of the process
  /// plugin with the config key was ignored, which is only the first time.
  pub fn should_warn_untrusted_config(&self, config_key: &str) -> bool {
    self.warned_untrusted_config_keys.borrow_mut().insert(config_key.to_string())
  }

  pub fn next_config_id(&self) -> FormatConfigId {
    // + 1 because 0 is reserved for uninitialized
    FormatConfigId::from_raw(self.next_config_id.next() + 1)
  }

  pub async fn resolve_plugins(self: &Rc<Self>, plugin_references: Vec<PluginSourceReference>) -> Result<Vec<Rc<PluginWrapper>>, ResolvePluginError> {
    let handles = plugin_references
      .into_iter()
      .map(|plugin_ref| {
        let resolver = self.clone();
        dprint_core::async_runtime::spawn(async move { resolver.resolve_plugin(plugin_ref).await })
      })
      .collect::<Vec<_>>();

    let results = future::join_all(handles).await;
    let mut plugins = Vec::with_capacity(results.len());
    for result in results {
      plugins.push(result??);
    }

    Ok(plugins)
  }

  /// Sets up a versioned npm plugin for `dprint add` — downloads, resolves the
  /// plugin file (detecting it when the specifier has no path), computes the
  /// checksum, and warms the cache — returning the resolved path + checksum to
  /// write into config. See [`PluginCache::resolve_npm_for_add`].
  pub async fn resolve_npm_for_add(
    &self,
    specifier: &crate::utils::NpmSpecifier,
    path_was_explicit: bool,
    base_dir: Option<&crate::environment::CanonicalizedPathBuf>,
  ) -> Result<crate::plugins::NpmAddResolution, PluginCacheError> {
    self.plugin_cache.resolve_npm_for_add(specifier, path_was_explicit, base_dir).await
  }

  /// Downloads a remote plugin for `dprint add`, computes its checksum, and
  /// warms the cache. See [`PluginCache::resolve_remote_for_add`].
  pub async fn resolve_remote_for_add(&self, plugin_reference: &PluginSourceReference) -> Result<String, PluginCacheError> {
    self.plugin_cache.resolve_remote_for_add(plugin_reference).await
  }

  /// Whether the plugin can be used without downloading it (see
  /// `PluginCache::is_installed`).
  pub fn is_installed(&self, plugin_reference: &PluginSourceReference) -> bool {
    self.options.custom_plugins.find_registered(plugin_reference).is_some()
      || self.get_resolved_plugin_info(plugin_reference).is_some()
      || self.plugin_cache.is_installed(plugin_reference)
  }

  /// Gets the information of the plugin when it's set up without setting it
  /// up (which runs a process plugin to get its information).
  pub fn get_set_up_plugin_info(&self, plugin_reference: &PluginSourceReference) -> Option<ReceivedPluginInfo> {
    self
      .get_resolved_plugin_info(plugin_reference)
      .or_else(|| self.plugin_cache.get_set_up_plugin_info(plugin_reference))
  }

  /// Gets the SHA-256 checksum of a local process plugin that's referenced
  /// without a checksum (see `PluginCache::local_process_plugin_checksum`).
  pub fn local_process_plugin_checksum(&self, plugin_reference: &PluginSourceReference) -> Option<String> {
    self.plugin_cache.local_process_plugin_checksum(plugin_reference)
  }

  /// Gets whether a local process plugin that's referenced without a checksum
  /// is the one that ran (see `PluginCache::is_set_up_local_plugin_unchanged`).
  pub fn is_set_up_local_plugin_unchanged(&self, plugin_reference: &PluginSourceReference) -> bool {
    self.plugin_cache.is_set_up_local_plugin_unchanged(plugin_reference)
  }

  /// Gets the files the plugin matched the last time an editor resolved the
  /// config file with it, which doesn't set it up.
  pub fn get_last_file_matching_info(&self, plugin_reference: &PluginSourceReference, config: &str) -> Option<FileMatchingInfo> {
    self.plugin_cache.get_last_file_matching_info(plugin_reference, config)
  }

  pub async fn store_file_matching_info(
    &self,
    plugin_reference: &PluginSourceReference,
    config: &str,
    file_matching: &FileMatchingInfo,
  ) -> Result<(), PluginCacheError> {
    self.plugin_cache.store_file_matching_info(plugin_reference, config, file_matching).await
  }

  fn get_resolved_plugin_info(&self, plugin_reference: &PluginSourceReference) -> Option<ReceivedPluginInfo> {
    let memory_cache = self.memory_cache.borrow();
    let plugin = memory_cache.get(plugin_reference)?.get()?;
    Some(plugin.info().clone())
  }

  /// Gets the npm registry the plugin is from when it isn't the default one
  /// (see `PluginCache::get_npm_registry`).
  pub fn get_npm_registry(&self, plugin_reference: &PluginSourceReference) -> Option<String> {
    self.plugin_cache.get_npm_registry(plugin_reference)
  }

  /// Gets what the plugin needs to download that the download policy doesn't
  /// allow without asking the user (see `UntrustedDownloadError`), which is the
  /// url it's downloaded from and the proxy of an `.npmrc` file that it's
  /// downloaded through (see `NpmrcProxy`), or the `.npmrc` file on another
  /// machine that needs to be read to know the url (see `NpmrcChain::load`).
  pub fn get_disallowed_downloads(&self, plugin_reference: &PluginSourceReference) -> Vec<String> {
    let download_policy = self.environment.download_policy();
    // ex. the cli, which doesn't need to look up whether it's installed for this
    if matches!(download_policy, DownloadPolicy::All) || self.is_installed(plugin_reference) {
      return Vec::new();
    }
    let mut downloads = Vec::new();
    let is_npm = matches!(plugin_reference.path_source, PathSource::Npm(_));
    match self.plugin_cache.get_download_url(plugin_reference) {
      // resolving it errors instead of downloading it, so there's nothing to ask about
      Ok(_) if !self.options.auto_install.allows(plugin_reference) => return downloads,
      Ok(Some(url)) if self.downloader().allowed_hosts().ensure_allows_url(&url).is_err() => return downloads,
      // a registry allows each package from it, unlike a url
      Ok(Some(url)) if is_npm => {
        if let Err(err) = download_policy.ensure_allows_npm_registry(&url) {
          downloads.push(err.download);
        }
      }
      Ok(Some(url)) if !download_policy.allows(&url) => downloads.push(url.to_string()),
      Ok(_) => {}
      Err(err) => downloads.push(err.download),
    }
    if let Some(proxy) = self
      .plugin_cache
      .get_download_npmrc_proxy(plugin_reference)
      .filter(|proxy| !download_policy.allows_npmrc_proxy(proxy))
    {
      downloads.push(proxy.to_download());
    }
    downloads
  }

  pub async fn resolve_plugin(&self, plugin_reference: PluginSourceReference) -> Result<Rc<PluginWrapper>, ResolvePluginError> {
    let cell = {
      let mut mem_cache = self.memory_cache.borrow_mut();
      mem_cache
        .entry(plugin_reference.clone())
        .or_insert_with(|| Rc::new(tokio::sync::OnceCell::new()))
        .clone()
    };
    cell
      .get_or_try_init(|| async {
        if let Some(custom_plugin) = self.options.custom_plugins.find_registered(&plugin_reference) {
          let plugin = custom_plugin.instantiate(self.environment.clone(), &self.wasm_module_creator).await?;
          return Ok(Rc::new(PluginWrapper::new(plugin)));
        }
        if self.is_reloadable(&plugin_reference) && !self.options.auto_install.allows(&plugin_reference) {
          return Err(ResolvePluginError::CannotReloadAutoInstall {
            display: plugin_reference.display(),
          });
        }
        // don't forget what can't be downloaded again
        if self.is_reloadable(&plugin_reference)
          && let PathSource::Remote(source) = &plugin_reference.path_source
        {
          self
            .downloader()
            .allowed_hosts()
            .ensure_allows_url(&source.url)
            .map_err(|err| ResolvePluginError::CannotReloadHostNotAllowed {
              display: plugin_reference.display(),
              err,
            })?;
        }
        if self.should_reload(&plugin_reference) {
          self
            .plugin_cache
            .forget(&plugin_reference)
            .await
            .map_err(|err| ResolvePluginError::ForgetForReload {
              display: plugin_reference.display(),
              err,
            })?;
        }
        match create_plugin(&self.plugin_cache, self.environment.clone(), &plugin_reference, &self.wasm_module_creator).await {
          Ok(created) => Ok(Rc::new(PluginWrapper {
            was_set_up: created.was_set_up,
            ..PluginWrapper::new(created.plugin)
          })),
          Err(err) => {
            // keep what's in the cache when it couldn't be set up again
            if !self.options.auto_install.allows(&plugin_reference) {
              return Err(ResolvePluginError::ResolvePlugin {
                display: plugin_reference.display(),
                err: Box::new(err),
              });
            }
            match self.plugin_cache.forget(&plugin_reference).await {
              Ok(()) => {}
              Err(inner_err) => {
                return Err(ResolvePluginError::ResolveAndForget {
                  display: plugin_reference.display(),
                  err: Box::new(err),
                  forget_err: inner_err,
                });
              }
            }
            Err(ResolvePluginError::ResolvePlugin {
              display: plugin_reference.display(),
              err: Box::new(err),
            })
          }
        }
      })
      .await
      .cloned()
  }

  /// Whether the plugin should be downloaded again, which is only once per
  /// process even when the plugins are shut down and resolved again (ex. the
  /// language server after a config change). Local plugins are already
  /// checked for changes.
  fn should_reload(&self, plugin_reference: &PluginSourceReference) -> bool {
    self.is_reloadable(plugin_reference) && self.reloaded.borrow_mut().insert(plugin_reference.clone())
  }

  fn is_reloadable(&self, plugin_reference: &PluginSourceReference) -> bool {
    self.options.reload_plugins && matches!(plugin_reference.path_source, PathSource::Remote(_))
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironmentBuilder;
  use crate::utils::Downloader;

  #[cfg(windows)]
  #[test]
  fn should_need_reading_an_npmrc_on_another_machine_allowed_to_know_where_an_npm_plugin_is_downloaded_from() {
    use crate::environment::TestEnvironment;
    use crate::utils::DownloadPolicy;
    use crate::utils::NpmSpecifier;
    use std::path::Path;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    // ex. a file that sets a company's registry for its scope, which isn't in the test file system
    environment.symlink(r"\\server\share\dir\npmrc", "/repo/.npmrc").unwrap();
    environment.set_download_policy(DownloadPolicy::for_editor(&environment));
    let resolver = PluginResolver::new(
      environment.clone(),
      PluginCache::new(Downloader::for_testing(&environment)),
      PluginResolverOptions::default(),
    );
    let reference = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "@acme/plugin".to_string(),
          version: Some("1.0.0".to_string()),
          path: "plugin.wasm".to_string(),
        },
        Some(environment.canonicalize("/repo").unwrap()),
      ),
      checksum: None,
    };
    let npmrc_download = format!(r"{} -> \\server\share\dir\npmrc", Path::new("/repo").join(".npmrc").display());
    // it isn't downloaded from the default registry without reading the file that may set another
    assert_eq!(resolver.get_disallowed_downloads(&reference), vec![npmrc_download.clone()]);
    assert_eq!(resolver.get_npm_registry(&reference), None);
    // and then it's downloaded from the registry the file sets, which is the default one when it doesn't exist
    environment.download_policy().allow(&[npmrc_download]);
    assert_eq!(resolver.get_disallowed_downloads(&reference), Vec::<String>::new());
    assert_eq!(resolver.get_npm_registry(&reference), None);
    assert_eq!(environment.file_read_count("/repo/.npmrc"), 1);
  }

  #[test]
  fn should_reload_remote_plugin_once_per_process() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin().build();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let url = "https://plugins.dprint.dev/test-plugin.wasm";
        let reference = PluginSourceReference {
          path_source: PathSource::new_remote(url.parse().unwrap()),
          checksum: None,
        };

        // cached by a previous process
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions::default(),
        ));
        resolver.resolve_plugins(vec![reference.clone()]).await.unwrap();
        assert_eq!(environment.remote_file_request_count(url), 1);
        resolver.clear_and_shutdown_initialized().await;

        // reloading downloads it again, but only once in the process
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions {
            reload_plugins: true,
            ..Default::default()
          },
        ));
        resolver.resolve_plugins(vec![reference.clone()]).await.unwrap();
        assert_eq!(environment.remote_file_request_count(url), 2);
        resolver.clear_and_shutdown_initialized().await;
        resolver.resolve_plugins(vec![reference.clone()]).await.unwrap();
        assert_eq!(environment.remote_file_request_count(url), 2);
        resolver.clear_and_shutdown_initialized().await;

        // not reloading uses the cache
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions::default(),
        ));
        resolver.resolve_plugins(vec![reference]).await.unwrap();
        assert_eq!(environment.remote_file_request_count(url), 2);
        resolver.clear_and_shutdown_initialized().await;
      }
    });
    // compiled for the first download and the reload only
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Compiling https://plugins.dprint.dev/test-plugin.wasm",
        "Compiling https://plugins.dprint.dev/test-plugin.wasm"
      ]
    );
  }

  #[test]
  fn should_not_install_plugin_when_auto_install_never() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin().build();
    let url = "https://plugins.dprint.dev/test-plugin.wasm";
    let reference = PluginSourceReference {
      path_source: PathSource::new_remote(url.parse().unwrap()),
      checksum: None,
    };
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions {
            auto_install: AutoInstallPlugins::Never,
            ..Default::default()
          },
        ));
        let err = resolver.resolve_plugins(vec![reference]).await.err().unwrap();
        assert_eq!(
          dprint_core::plugins::error_to_string(&err),
          format!("Error resolving plugin {url}: The plugin is not installed and DPRINT_AUTO_INSTALL prevents installing it automatically. Run `dprint install` to install it.")
        );
        assert_eq!(environment.remote_file_request_count(url), 0);
      }
    });
  }

  #[test]
  fn should_use_cached_plugin_when_auto_install_never() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin().build();
    let url = "https://plugins.dprint.dev/test-plugin.wasm";
    let reference = PluginSourceReference {
      path_source: PathSource::new_remote(url.parse().unwrap()),
      checksum: None,
    };
    environment.run_in_runtime({
      let environment = environment.clone();
      let reference = reference.clone();
      async move {
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions::default(),
        ));
        resolver.resolve_plugins(vec![reference.clone()]).await.unwrap();
        resolver.clear_and_shutdown_initialized().await;
        assert_eq!(environment.remote_file_request_count(url), 1);

        // a cached plugin is used without downloading it again
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions {
            auto_install: AutoInstallPlugins::Never,
            ..Default::default()
          },
        ));
        resolver.resolve_plugins(vec![reference.clone()]).await.unwrap();
        resolver.clear_and_shutdown_initialized().await;
        assert_eq!(environment.remote_file_request_count(url), 1);

        // and `--reload` cannot be used to download it again
        let resolver = Rc::new(PluginResolver::new(
          environment.clone(),
          PluginCache::new(Downloader::for_testing(&environment)),
          PluginResolverOptions {
            reload_plugins: true,
            auto_install: AutoInstallPlugins::Never,
            ..Default::default()
          },
        ));
        assert!(resolver.resolve_plugins(vec![reference]).await.is_err());
        assert_eq!(environment.remote_file_request_count(url), 1);
        let _ = environment.take_stderr_messages();
      }
    });
  }
}
