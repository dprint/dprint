use boxed_error::Boxed;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::SystemTime;

use dprint_core::plugins::FileMatchingInfo;
use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;

use super::cache_fs_locks::CacheFsLockGuard;
use super::cache_fs_locks::CacheFsLockPool;
use super::cache_meta::ConfigFileMatching;
use super::cache_meta::LocalStamp;
use super::cache_meta::PluginCacheMeta;
use super::cache_meta::WritePluginCacheMetaError;
use super::cache_meta::current_signature;
use super::cache_meta::entry_hash;
use super::cache_meta::npm_cache_dir;
use super::cache_meta::plugins_dir;
use super::cache_meta::process_dir_path;
use super::cache_meta::read_meta;
use super::cache_meta::remove_entry;
use super::cache_meta::to_unix_millis;
use super::cache_meta::wasm_artifact_path;
use super::cache_meta::write_meta;
use super::implementations::LocalManifestExecutable;
use super::implementations::SetupPluginDest;
use super::implementations::SetupPluginError;
use super::implementations::SetupPluginOptions;
use super::implementations::get_local_manifest_executable;
use super::implementations::get_local_manifest_unpinned_file;
use super::implementations::get_process_plugin_os_path;
use super::implementations::is_manifest_reference_pinned;
use super::implementations::parse_process_plugin_file;
use super::implementations::setup_plugin;
use super::npm_resolution;
use super::npm_resolution::NpmExecutableLocation;
use super::npm_resolution::NpmResolutionError;
use url::Url;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::plugins::AutoInstallError;
use crate::plugins::AutoInstallPlugins;
use crate::plugins::PluginSourceReference;
use crate::plugins::ReceivedPluginInfo;
use crate::plugins::not_installed_error;
use crate::utils::DownloadError;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use crate::utils::NpmSpecifier;
use crate::utils::NpmrcProxy;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::UntrustedDownloadError;
use crate::utils::VerifyChecksumError;
use crate::utils::get_sha256_checksum;
use crate::utils::resolve_url_or_file_path_to_path_source;
use crate::utils::verify_sha256_checksum;

#[derive(Debug, Boxed)]
pub struct PluginCacheError(pub Box<PluginCacheErrorKind>);

#[derive(Debug, thiserror::Error)]
pub enum PluginCacheErrorKind {
  #[error(transparent)]
  UntrustedDownload(#[from] UntrustedDownloadError),
  #[error(transparent)]
  AutoInstall(#[from] AutoInstallError),
  #[error(transparent)]
  Download(#[from] DownloadError),
  #[error(transparent)]
  NpmResolution(#[from] NpmResolutionError),
  #[error(transparent)]
  SetupPlugin(#[from] SetupPluginError),
  #[error(transparent)]
  WriteMeta(#[from] WritePluginCacheMetaError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error("Resolving {specifier}")]
  Resolving {
    specifier: String,
    #[source]
    err: NpmResolutionError,
  },
  #[error("Setting up {display}")]
  SettingUp {
    display: String,
    #[source]
    err: PluginCacheError,
  },
  #[error("Internal error: resolve_npm_for_add requires a versioned specifier")]
  AddRequiresVersionedSpecifier,
  #[error("Internal error: registry resolve did not compute a checksum")]
  AddMissingChecksum,
  #[error("Internal error: resolve_remote_for_add requires a remote source")]
  AddRequiresRemoteSource,
  #[error("Could not determine plugin kind for {display}")]
  UnknownPluginKind { display: String },
  #[error("Expected local path for npm node_modules plugin")]
  ExpectedLocalPathForNodeModules,
  #[error("npm plugins should be resolved before reaching get_plugin")]
  UnexpectedNpmPlugin,
  #[error("Invalid checksum specified in configuration file. Check the plugin's release notes for what the expected checksum is.\n\n{0}")]
  InvalidChecksum(VerifyChecksumError),
  #[error(
    "The plugin must have a checksum specified for security reasons \
    since it is not a Wasm plugin. Check the plugin's release notes for what \
    the checksum is or if you trust the source, you may specify: {display}@{actual}"
  )]
  MissingChecksum { display: String, actual: String },
  #[error(
    "The checksum of {path} doesn't match its checksum in the process plugin's manifest file {manifest}. \
    If it changed on purpose (ex. it was rebuilt), update its checksum in the manifest file and the manifest file's checksum in the configuration file.\n\n{err}"
  )]
  InvalidManifestExecutableChecksum { path: String, manifest: String, err: VerifyChecksumError },
  #[error(
    "Expected a checksum in the process plugin's manifest file {display} for the current platform because the manifest file has a checksum in the configuration file, which pins what it references."
  )]
  PinnedManifestMissingChecksum { display: String },
  #[error("Internal error: expected the process plugin's executable to be in the npm cache")]
  ExecutableOutsideNpmCache(#[source] std::path::StripPrefixError),
  #[error("Internal error: cache key requested for unversioned npm specifier {specifier} — this should have been mapped to a local path.")]
  UnversionedNpmCacheKey { specifier: String },
}

impl PluginCacheError {
  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self.as_kind() {
      PluginCacheErrorKind::UntrustedDownload(err) => Some(err),
      PluginCacheErrorKind::Download(err) => err.as_untrusted_download(),
      PluginCacheErrorKind::NpmResolution(err) => err.as_untrusted_download(),
      PluginCacheErrorKind::SetupPlugin(err) => err.as_untrusted_download(),
      PluginCacheErrorKind::Resolving { err, .. } => err.as_untrusted_download(),
      PluginCacheErrorKind::SettingUp { err, .. } => err.as_untrusted_download(),
      PluginCacheErrorKind::AutoInstall(_)
      | PluginCacheErrorKind::WriteMeta(_)
      | PluginCacheErrorKind::Io(_)
      | PluginCacheErrorKind::AddRequiresVersionedSpecifier
      | PluginCacheErrorKind::AddMissingChecksum
      | PluginCacheErrorKind::AddRequiresRemoteSource
      | PluginCacheErrorKind::UnknownPluginKind { .. }
      | PluginCacheErrorKind::ExpectedLocalPathForNodeModules
      | PluginCacheErrorKind::UnexpectedNpmPlugin
      | PluginCacheErrorKind::InvalidChecksum(_)
      | PluginCacheErrorKind::MissingChecksum { .. }
      | PluginCacheErrorKind::InvalidManifestExecutableChecksum { .. }
      | PluginCacheErrorKind::PinnedManifestMissingChecksum { .. }
      | PluginCacheErrorKind::ExecutableOutsideNpmCache(_)
      | PluginCacheErrorKind::UnversionedNpmCacheKey { .. } => None,
    }
  }
}

pub struct PluginCacheItem {
  pub file_path: PathBuf,
  pub info: ReceivedPluginInfo,
  pub plugin_kind: PluginKind,
  /// Whether this process set the plugin up (downloaded, compiled, or
  /// extracted it) instead of it already being in the cache.
  pub was_set_up: bool,
  /// The command in a process plugin's manifest file to run instead of its
  /// executable, whose `./` items are in the directory at `file_path`.
  pub process_command: Option<Vec<String>>,
}

/// What [`PluginCache::resolve_npm_for_add`] resolved: the plugin kind, the
/// plugin file path within the package (detected for a pathless specifier), and
/// the tarball checksum — for the caller to write into the config entry.
pub struct NpmAddResolution {
  pub plugin_kind: PluginKind,
  pub path: String,
  pub checksum: String,
}

/// Inputs to [`PluginCache::setup_and_store`]. `hash`/`cache_key` identify the
/// cache entry; the rest is the resolved plugin to set up.
struct SetupAndStoreOptions<'a> {
  hash: &'a str,
  cache_key: &'a str,
  resolved_source: &'a PathSource,
  file_bytes: Vec<u8>,
  plugin_kind: PluginKind,
  pre_resolved_executable: Option<npm_resolution::PreResolvedProcessPluginExecutable>,
  local_stamps: Option<Vec<LocalStamp>>,
  /// The checksum of a process plugin's executable that's referenced by its path.
  executable_checksum: Option<String>,
  /// Whether a process plugin's manifest may reference a file next to it
  /// without a checksum, which is only for a manifest the config file
  /// references (not one from npm, which the package manager installs).
  allows_unpinned_local_files: bool,
}

/// Inputs to [`PluginCache::verify_and_store_plugin`]: the resolved bytes plus
/// the cache identity, ready to verify and store.
struct VerifyAndStoreOptions<'a> {
  source_reference: &'a PluginSourceReference,
  cache_key: &'a str,
  hash: &'a str,
  file_bytes: Vec<u8>,
  resolved_source: PathSource,
  primary_stamp: Option<LocalStamp>,
  /// The executable that a local manifest references instead of a zip file.
  manifest_executable: Option<LocalManifestExecutable>,
}

/// The most config files a plugin's cache entry remembers the files the
/// plugin matched for (see `PluginCache::store_file_matching_info`), which
/// are the ones the editors resolved most recently.
const MAX_FILE_MATCHING_CONFIG_FILES: usize = 50;

/// On-disk cache of set-up plugins.
///
/// Each plugin gets a flat pair of files under `<cache>/plugins/` keyed by a
/// hash of its source: a `<hash>.json` sidecar ([`PluginCacheMeta`]) plus the
/// artifact itself (`<hash>.cwasm` for wasm, a `<hash>/` extract dir for
/// process plugins). There is no global manifest, so caching or forgetting one
/// plugin never rewrites state for the others.
pub struct PluginCache<TEnvironment: Environment> {
  environment: TEnvironment,
  downloader: Downloader<TEnvironment>,
  fs_locks: CacheFsLockPool<TEnvironment>,
  /// Memoized npm registry resolutions keyed on (package name, config dir).
  /// The same key is hit multiple times per plugin (cache lookup, store,
  /// forget cleanup) and resolving logs a warning for bad credentials, which
  /// should only show up once.
  registry_cache: Mutex<HashMap<RegistryUrlKey, npm_resolution::NpmRegistryResolution>>,
  /// The `.npmrc` files found walking up from each config dir, read once per
  /// run and shared by every npm plugin resolved from that dir.
  npmrc_cache: Mutex<HashMap<Option<PathBuf>, Arc<npm_resolution::NpmrcChain>>>,
  /// The hashes of the entries this process set up, which is used to tell a
  /// plugin that was just set up from one that was already in the cache.
  set_up_hashes: Mutex<HashSet<String>>,
  /// The checksums of the files of local process plugins referenced without a
  /// checksum, which are only read again when they change (see
  /// `local_process_plugin_checksum`).
  local_process_plugin_checksums: Mutex<HashMap<PathBuf, LocalProcessPluginChecksum>>,
  /// The signature folded into the hash of every entry (see `current_signature`),
  /// which is the same for the whole run, so it's only computed once.
  signature: OnceLock<String>,
  auto_install: AutoInstallPlugins,
}

impl<TEnvironment> PluginCache<TEnvironment>
where
  TEnvironment: Environment,
{
  pub fn new(downloader: Downloader<TEnvironment>) -> Self {
    let environment = downloader.environment().clone();
    PluginCache {
      fs_locks: CacheFsLockPool::new(environment.clone()),
      registry_cache: Mutex::new(HashMap::new()),
      npmrc_cache: Mutex::new(HashMap::new()),
      set_up_hashes: Mutex::new(HashSet::new()),
      local_process_plugin_checksums: Mutex::new(HashMap::new()),
      signature: OnceLock::new(),
      auto_install: AutoInstallPlugins::Always,
      environment,
      downloader,
    }
  }

  pub fn downloader(&self) -> &Downloader<TEnvironment> {
    &self.downloader
  }

  fn signature(&self) -> &str {
    self.signature.get_or_init(|| current_signature(&self.environment))
  }

  pub fn with_auto_install(mut self, auto_install: AutoInstallPlugins) -> Self {
    self.auto_install = auto_install;
    self
  }

  /// Whether the plugin may be set up, which is also whether it may be removed
  /// from the cache in order to set it up again.
  pub fn can_set_up(&self, source_reference: &PluginSourceReference) -> bool {
    self.auto_install.allows(source_reference)
  }

  pub async fn forget_and_recreate(&self, source_reference: &PluginSourceReference) -> Result<PluginCacheItem, PluginCacheError> {
    // lock on the same key the inner forget+resolve will use so this whole
    // forget-then-recreate sequence appears atomic to other processes. For
    // unversioned npm that's the resolved node_modules path (see
    // `cache_source_for_forget`); fall back to the source itself otherwise.
    let lock_source = self
      .cache_source_for_forget(&source_reference.path_source)
      .unwrap_or_else(|| source_reference.path_source.clone());
    let _setup_guard = self.fs_locks.lock(&lock_source).await;
    self.forget(source_reference).await?;
    self.get_plugin_cache_item(source_reference).await
  }

  pub async fn forget(&self, source_reference: &PluginSourceReference) -> Result<(), PluginCacheError> {
    // Unversioned npm specifiers cache under their resolved local node_modules
    // path, not under the npm path. Translate so we target the same key the
    // resolve flow stored under. If the package is no longer in node_modules we
    // have no path to key on, so there's nothing to forget.
    let Some(cache_source) = self.cache_source_for_forget(&source_reference.path_source) else {
      return Ok(());
    };
    // Lock on the same key the resolve flow uses (`get_local_plugin` for
    // unversioned npm), not the original npm PathSource — otherwise a
    // concurrent process resolving the same plugin would lock on a different
    // key and we'd race between remove_entry here and setup over there.
    let _setup_guard = self.fs_locks.lock(&cache_source).await;
    let cache_key = match self.compute_cache_key(&cache_source, local_checksum(source_reference)) {
      // the registry isn't known until an `.npmrc` file may be read, so there's
      // no entry it could be found by
      Err(err) if err.as_untrusted_download().is_some() => return Ok(()),
      result => result?,
    };
    let hash = entry_hash(&cache_key, self.signature());
    // also remove the per-platform npm package a process plugin's executable is
    // run from, so that setting the plugin up again gets a fresh copy of it,
    // which it can't when it may not be downloaded
    if self.auto_install.allows_download(PluginKind::Process)
      && let Some(package_dir) = read_meta(&hash, &self.environment).and_then(|meta| self.npm_executable_package_dir(&meta))
    {
      npm_resolution::remove_npm_package_dir(&package_dir, &self.environment);
    }
    remove_entry(&hash, &self.environment);

    // also remove the npm tarball extract dir for versioned npm specifiers
    if let PathSource::Npm(npm_source) = &source_reference.path_source
      && let Some(version) = &npm_source.specifier.version
    {
      let start_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
      let registry = self.resolve_registry_url(&npm_source.specifier.name, start_dir)?;
      let registry_segment = npm_resolution::registry_dir_segment(&registry);
      let extract_dir = npm_resolution::get_npm_extract_dir(&registry_segment, &npm_source.specifier.name, version, &self.environment);
      npm_resolution::remove_npm_package_dir(&extract_dir, &self.environment);
    }

    Ok(())
  }

  /// Whether the executable of a process plugin that's run from the npm cache
  /// is still in the package that was verified when the plugin was set up.
  ///
  /// IMPORTANT: The package's directory is shared with anything else using the
  /// package and what uses it without a checksum can cause it to be downloaded
  /// again, so its recorded checksum must be checked before every use.
  fn is_npm_executable_usable(&self, meta: &PluginCacheMeta) -> bool {
    let Some(package_dir) = self.npm_executable_package_dir(meta) else {
      return false;
    };
    let Some(expected_checksum) = &meta.npm_executable_checksum else {
      return false;
    };
    // the expected checksum is the one written in the plugin's file, which may be in uppercase hex
    npm_resolution::read_npm_package_dir_checksum(&package_dir, &self.environment).is_some_and(|checksum| checksum.eq_ignore_ascii_case(expected_checksum))
      && meta
        .npm_executable_sub_path
        .as_deref()
        .is_some_and(|sub_path| self.environment.path_is_file(npm_cache_dir(&self.environment).join(sub_path)))
  }

  /// Gets the directory in the npm cache of the package that a process
  /// plugin's executable is run from (`<registry>/<name>@<version>` or
  /// `<registry>/@<scope>/<name>@<version>`).
  fn npm_executable_package_dir(&self, meta: &PluginCacheMeta) -> Option<PathBuf> {
    let sub_path = Path::new(meta.npm_executable_sub_path.as_deref()?);
    // don't trust the path to be within the npm cache
    if !sub_path.components().all(|c| matches!(c, Component::Normal(_))) {
      return None;
    }
    let mut components = sub_path.components();
    let mut dir = npm_cache_dir(&self.environment).join(components.next()?);
    let package = components.next()?;
    dir.push(package);
    if package.as_os_str().to_string_lossy().starts_with('@') {
      dir.push(components.next()?);
    }
    // the executable is a file within the package
    components.next()?;
    Some(dir)
  }

  /// Returns the `PathSource` whose cache key matches how the resolve flow
  /// stored the entry. For unversioned npm this is the resolved local
  /// node_modules path; for everything else it's the source itself. Returns
  /// `None` for an unversioned npm whose package is no longer in node_modules
  /// — without a local path we have no key to look up, so there's nothing to
  /// forget.
  fn cache_source_for_forget(&self, path_source: &PathSource) -> Option<PathSource> {
    if let PathSource::Npm(npm_source) = path_source
      && npm_source.specifier.version.is_none()
    {
      let base_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
      let fallback_dir = self.environment.cwd();
      let config_dir = base_dir.unwrap_or(fallback_dir.as_ref());
      return npm_resolution::find_npm_plugin_local_path(&npm_source.specifier, config_dir, &self.environment).ok();
    }
    Some(path_source.clone())
  }

  /// Whether the plugin can be used without downloading it, which is when it's
  /// in the cache or it isn't downloaded (ex. it's a file).
  pub fn is_installed(&self, source_reference: &PluginSourceReference) -> bool {
    !source_reference.is_downloaded() || self.get_set_up_plugin_info(source_reference).is_some()
  }

  /// Gets the information of the plugin when it's set up in the cache without
  /// setting it up (which runs a process plugin to get its information).
  pub fn get_set_up_plugin_info(&self, source_reference: &PluginSourceReference) -> Option<ReceivedPluginInfo> {
    self.set_up_meta(source_reference).map(|meta| meta.info)
  }

  /// Gets the SHA-256 checksum of a local process plugin that's referenced
  /// without a checksum, which an editor approves running. It's the checksum of
  /// its executable, or of its manifest along with the file next to it that
  /// the manifest references without a checksum. It's `None` when one of them
  /// isn't a regular file (ex. a device or a named pipe that would never
  /// finish being read) or can't be read.
  ///
  /// The files are only read again when they changed since the plugin was set
  /// up or they were last read, because an executable may be large and editors
  /// check it whenever they resolve the config file (see
  /// `get_unpinned_plugin_file_checksum`).
  pub fn local_process_plugin_checksum(&self, source_reference: &PluginSourceReference) -> Option<String> {
    // the cache entry is only used when the files didn't change since it was set up
    if let Some(checksum) = self.set_up_meta(source_reference).and_then(|meta| meta.executable_checksum) {
      return Some(checksum);
    }
    self.compute_local_process_plugin_checksum(source_reference)
  }

  /// Gets whether a local process plugin that's referenced without a checksum
  /// is set up and its files didn't change since (ex. it wasn't rebuilt while
  /// it ran), which means it's the one that ran.
  pub fn is_set_up_local_plugin_unchanged(&self, source_reference: &PluginSourceReference) -> bool {
    self.set_up_meta(source_reference).is_some_and(|meta| meta.executable_checksum.is_some())
  }

  /// Gets the files the plugin matched the last time an editor resolved the
  /// config file with it when it's set up in the cache. The config is what
  /// identifies the config file (ex. its url).
  pub fn get_last_file_matching_info(&self, source_reference: &PluginSourceReference, config: &str) -> Option<FileMatchingInfo> {
    self
      .set_up_meta(source_reference)?
      .config_file_matching
      .into_iter()
      .find(|entry| entry.config == config)
      .map(|entry| entry.file_matching)
  }

  /// Remembers the files the plugin matched when an editor resolved the config
  /// file with it (see `get_last_file_matching_info`).
  pub async fn store_file_matching_info(
    &self,
    source_reference: &PluginSourceReference,
    config: &str,
    file_matching: &FileMatchingInfo,
  ) -> Result<(), PluginCacheError> {
    let Some(path_source) = self.cache_source_for_forget(&source_reference.path_source) else {
      return Ok(());
    };
    // lock so that this doesn't write over what setting it up stores
    let _setup_guard = self.fs_locks.lock(&path_source).await;
    let cache_key = self.compute_cache_key(&path_source, local_checksum(source_reference))?;
    let hash = entry_hash(&cache_key, self.signature());
    let Some(mut meta) = self.cached_meta(&path_source, &hash, &cache_key) else {
      return Ok(());
    };
    let entries = &mut meta.config_file_matching;
    // it's only written when what's remembered for the config file changed, so
    // config files that share the plugin don't rewrite it whenever another of
    // them is resolved, unless it's the entry that storing another config file
    // would drop next, which is kept by moving it to the front
    let index = entries.iter().position(|entry| entry.config == config);
    if let Some(index) = index
      && entries[index].file_matching == *file_matching
      && index + 1 < MAX_FILE_MATCHING_CONFIG_FILES
    {
      return Ok(());
    }
    entries.retain(|entry| entry.config != config);
    entries.insert(
      0,
      ConfigFileMatching {
        config: config.to_string(),
        file_matching: file_matching.clone(),
      },
    );
    entries.truncate(MAX_FILE_MATCHING_CONFIG_FILES);
    Ok(write_meta(&hash, &meta, &self.environment)?)
  }

  /// Gets the npm registry the plugin is downloaded from when it's an npm
  /// package and the registry isn't the default one (ex. an `.npmrc` sets
  /// another one for its scope).
  pub fn get_npm_registry(&self, source_reference: &PluginSourceReference) -> Option<String> {
    match &source_reference.path_source {
      PathSource::Npm(npm_source) if npm_source.specifier.version.is_some() => {
        let start_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
        let url = self.resolve_registry_url(&npm_source.specifier.name, start_dir).ok()?;
        (!npm_resolution::is_default_registry(&url)).then_some(url)
      }
      _ => None,
    }
  }

  /// Gets the url the plugin is downloaded from, which is the registry for an
  /// npm package and `None` when it isn't downloaded (ex. it's a file).
  ///
  /// It errors when the registry isn't known until an `.npmrc` file that
  /// can't be read without asking the user is read (see `NpmrcChain::load`).
  pub fn get_download_url(&self, source_reference: &PluginSourceReference) -> Result<Option<Url>, UntrustedDownloadError> {
    Ok(match &source_reference.path_source {
      PathSource::Remote(remote_source) => Some(remote_source.url.clone()),
      PathSource::Npm(npm_source) if npm_source.specifier.version.is_some() => {
        let start_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
        Url::parse(&self.resolve_registry_url(&npm_source.specifier.name, start_dir)?).ok()
      }
      PathSource::Npm(_) | PathSource::Local(_) => None,
    })
  }

  /// Gets the proxy of an `.npmrc` file that isn't the user's own that an npm
  /// plugin is downloaded from its registry through (see `NpmrcProxy`).
  pub fn get_download_npmrc_proxy(&self, source_reference: &PluginSourceReference) -> Option<NpmrcProxy> {
    let PathSource::Npm(npm_source) = &source_reference.path_source else {
      return None;
    };
    npm_source.specifier.version.as_ref()?;
    let start_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
    let registry = self.resolve_registry(&npm_source.specifier.name, start_dir).ok()?;
    let url = Url::parse(&registry.url).ok()?;
    registry.npmrc_proxy_for(&url, self.downloader.allowed_hosts()).cloned()
  }

  pub async fn get_plugin_cache_item(&self, source_reference: &PluginSourceReference) -> Result<PluginCacheItem, PluginCacheError> {
    match &source_reference.path_source {
      PathSource::Remote(_) | PathSource::Local(_) => self.get_plugin(source_reference).await,
      PathSource::Npm(npm_source) => {
        if npm_source.specifier.version.is_some() {
          self.get_npm_registry_plugin(source_reference, npm_source).await
        } else {
          // resolve to a local path, then delegate to the local plugin caching
          // so file-change detection works the same as any local plugin
          let base_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
          let fallback_dir = self.environment.cwd();
          let config_dir = base_dir.unwrap_or(fallback_dir.as_ref());
          let resolved = npm_resolution::resolve_npm_from_node_modules(&npm_source.specifier, config_dir, self.auto_install, &self.downloader)
            .await
            .map_err(|err| {
              PluginCacheErrorKind::Resolving {
                specifier: npm_source.specifier.display(),
                err,
              }
              .into_box()
            })?;
          let local_ref = PluginSourceReference {
            path_source: resolved.local_path,
            checksum: None,
          };
          self.get_local_plugin(&local_ref, resolved.pre_resolved_executable).await.map_err(|err| {
            PluginCacheErrorKind::SettingUp {
              display: npm_source.specifier.display(),
              err,
            }
            .into_box()
          })
        }
      }
    }
  }

  async fn get_npm_registry_plugin(
    &self,
    source_reference: &PluginSourceReference,
    npm_source: &crate::utils::NpmPathSource,
  ) -> Result<PluginCacheItem, PluginCacheError> {
    let (cache_key, hash, _setup_guard) = match self.lookup_or_lock(&source_reference.path_source, source_reference.checksum.as_deref()).await? {
      CacheLookup::Hit(item) => return Ok(item),
      CacheLookup::Miss { cache_key, hash, guard } => (cache_key, hash, guard),
    };

    self.ensure_can_set_up(source_reference)?;

    let specifier = &npm_source.specifier;
    let checksum = source_reference.checksum.as_deref();
    let base_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
    let registry = self.resolve_registry(&specifier.name, base_dir)?;
    let resolved = npm_resolution::resolve_npm_from_registry(
      npm_resolution::ResolveNpmRegistryOptions {
        specifier,
        checksum,
        detect_path: false,
        establish_checksum: false,
        registry: &registry,
        config_dir: base_dir,
      },
      &self.downloader,
    )
    .await?;

    // npm-versioned content is pinned by name@version, so there are no local
    // stamps — a present entry is always a hit.
    self
      .setup_and_store(SetupAndStoreOptions {
        hash: &hash,
        cache_key: &cache_key,
        resolved_source: &resolved.local_path,
        file_bytes: resolved.plugin_bytes,
        plugin_kind: resolved.plugin_kind,
        pre_resolved_executable: resolved.pre_resolved_executable,
        local_stamps: None,
        executable_checksum: None,
        allows_unpinned_local_files: false,
      })
      .await
      .map_err(|err| {
        PluginCacheErrorKind::SettingUp {
          display: specifier.display(),
          err,
        }
        .into_box()
      })
  }

  /// Sets up a versioned npm plugin for `dprint add`: resolves the plugin file
  /// (detecting it for a pathless specifier), computes the tarball checksum, and
  /// warms the plugin cache so the first `dprint fmt` is a hit. Returns the
  /// resolved path + checksum for the caller to write into config. Reuses the
  /// checksum sidecar to skip the download on a repeat add.
  pub async fn resolve_npm_for_add(
    &self,
    specifier: &NpmSpecifier,
    path_was_explicit: bool,
    base_dir: Option<&CanonicalizedPathBuf>,
  ) -> Result<NpmAddResolution, PluginCacheError> {
    let version = specifier
      .version
      .as_deref()
      .ok_or(PluginCacheErrorKind::AddRequiresVersionedSpecifier.into_box())?;
    let base_dir_ref = base_dir.map(|d| d.as_ref());

    // fast path: a prior add/format cached this version's tarball checksum, so
    // skip the re-download. The kind comes from the real path/files (NOT a
    // package-level cached kind, which would be wrong for a package shipping
    // multiple plugins): an explicit path determines its own kind; a pathless
    // specifier is re-detected from the already-extracted package.
    if let Some(checksum) = npm_resolution::read_npm_tarball_checksum(&specifier.name, version, base_dir_ref, &self.environment) {
      if path_was_explicit {
        return Ok(NpmAddResolution {
          plugin_kind: specifier.plugin_kind(),
          path: specifier.path.clone(),
          checksum,
        });
      }
      if let Some((path, plugin_kind)) = npm_resolution::detect_extracted_npm_plugin(&specifier.name, version, base_dir_ref, &self.environment) {
        return Ok(NpmAddResolution { plugin_kind, path, checksum });
      }
      // the extract dir is gone (or has no conventional plugin file) — fall
      // through to a full resolve, which re-downloads and re-detects.
    }

    let registry = self.resolve_registry(&specifier.name, base_dir_ref)?;
    let resolved = npm_resolution::resolve_npm_from_registry(
      npm_resolution::ResolveNpmRegistryOptions {
        specifier,
        checksum: None,
        detect_path: !path_was_explicit,
        establish_checksum: true,
        registry: &registry,
        config_dir: base_dir_ref,
      },
      &self.downloader,
    )
    .await?;
    let checksum = resolved.tarball_checksum.clone().ok_or(PluginCacheErrorKind::AddMissingChecksum.into_box())?;

    // warm the compiled cache under the resolved path's key so the first
    // `dprint fmt` is a hit (the key ignores the checksum, so writing it to
    // config afterward still matches).
    let resolved_specifier = NpmSpecifier {
      name: specifier.name.clone(),
      version: Some(version.to_string()),
      path: resolved.resolved_path.clone(),
    };
    let path_source = PathSource::new_npm(resolved_specifier, base_dir.cloned());
    if let CacheLookup::Miss { cache_key, hash, .. } = self.lookup_or_lock(&path_source, None).await? {
      self
        .setup_and_store(SetupAndStoreOptions {
          hash: &hash,
          cache_key: &cache_key,
          resolved_source: &resolved.local_path,
          file_bytes: resolved.plugin_bytes,
          plugin_kind: resolved.plugin_kind,
          pre_resolved_executable: resolved.pre_resolved_executable,
          local_stamps: None,
          executable_checksum: None,
          allows_unpinned_local_files: false,
        })
        .await
        .map_err(|err| {
          PluginCacheErrorKind::SettingUp {
            display: specifier.display(),
            err,
          }
          .into_box()
        })?;
    }

    Ok(NpmAddResolution {
      plugin_kind: resolved.plugin_kind,
      path: resolved.resolved_path,
      checksum,
    })
  }

  /// Downloads a remote plugin for `dprint add`, computes its checksum, and
  /// warms the plugin cache so the first `dprint fmt` is a hit. Returns the
  /// checksum for the caller to write into config.
  pub async fn resolve_remote_for_add(&self, source_reference: &PluginSourceReference) -> Result<String, PluginCacheError> {
    let remote = match &source_reference.path_source {
      PathSource::Remote(remote) => remote,
      _ => return Err(PluginCacheErrorKind::AddRequiresRemoteSource.into_box()),
    };
    let plugin_kind = source_reference.plugin_kind().ok_or_else(|| {
      PluginCacheErrorKind::UnknownPluginKind {
        display: source_reference.display(),
      }
      .into_box()
    })?;
    let (resolved_url, file) = self.downloader.download_file_err_404(&remote.url, DownloadOptions::default()).await?;
    let file_bytes = file.content;
    let checksum = get_sha256_checksum(&file_bytes);

    if let CacheLookup::Miss { cache_key, hash, .. } = self.lookup_or_lock(&source_reference.path_source, source_reference.checksum.as_deref()).await? {
      let resolved_source = PathSource::new_remote(resolved_url.into_owned());
      self
        .setup_and_store(SetupAndStoreOptions {
          hash: &hash,
          cache_key: &cache_key,
          resolved_source: &resolved_source,
          file_bytes,
          plugin_kind,
          pre_resolved_executable: None,
          local_stamps: None,
          executable_checksum: None,
          allows_unpinned_local_files: false,
        })
        .await
        .map_err(|err| {
          PluginCacheErrorKind::SettingUp {
            display: source_reference.display(),
            err,
          }
          .into_box()
        })?;
    }

    Ok(checksum)
  }

  /// Gets a plugin from a local path (node_modules). No checksum required since it's a local file.
  async fn get_local_plugin(
    &self,
    source_reference: &PluginSourceReference,
    pre_resolved_executable: Option<npm_resolution::PreResolvedProcessPluginExecutable>,
  ) -> Result<PluginCacheItem, PluginCacheError> {
    let local_path = source_reference
      .path_source
      .maybe_local_path()
      .ok_or(PluginCacheErrorKind::ExpectedLocalPathForNodeModules.into_box())?
      .clone();

    let executable_path = pre_resolved_executable.as_ref().map(|executable| executable.executable_path.as_path());
    let (cache_key, hash, _setup_guard) = match self
      .lookup_or_lock_with_executable(&source_reference.path_source, source_reference.checksum.as_deref(), executable_path)
      .await?
    {
      CacheLookup::Hit(item) => return Ok(item),
      CacheLookup::Miss { cache_key, hash, guard } => (cache_key, hash, guard),
    };

    // stamp the source file *before* reading it, so an edit during our read is
    // caught next run (the stored stamp predates the bytes we compile).
    let primary_stamp = self.stamp_for(&local_path);
    let file_bytes = self.environment.read_file_bytes(&local_path)?;
    let plugin_kind = source_reference.plugin_kind().ok_or_else(|| {
      PluginCacheErrorKind::UnknownPluginKind {
        display: source_reference.display(),
      }
      .into_box()
    })?;

    // for a process plugin, `build_local_stamps` also stamps its per-platform
    // executable (or the archive it's in), so that a change to it (ex. the
    // package manager updating it) invalidates the cache.
    let local_stamps = self.build_local_stamps(
      primary_stamp,
      &source_reference.path_source,
      &file_bytes,
      plugin_kind,
      pre_resolved_executable.as_ref(),
    );
    self
      .setup_and_store(SetupAndStoreOptions {
        hash: &hash,
        cache_key: &cache_key,
        resolved_source: &source_reference.path_source,
        file_bytes,
        plugin_kind,
        pre_resolved_executable,
        local_stamps,
        executable_checksum: None,
        allows_unpinned_local_files: false,
      })
      .await
  }

  async fn get_plugin(&self, source_reference: &PluginSourceReference) -> Result<PluginCacheItem, PluginCacheError> {
    if let PathSource::Local(local) = &source_reference.path_source
      && source_reference.path_source.is_local_executable()
    {
      return self.get_local_executable_plugin(source_reference, local.path.as_ref()).await;
    }
    if let PathSource::Local(local) = &source_reference.path_source
      && source_reference.plugin_kind() == Some(PluginKind::Process)
    {
      return self.get_local_manifest_plugin(source_reference, local.path.as_ref()).await;
    }

    let (cache_key, hash, _setup_guard) = match self.lookup_or_lock(&source_reference.path_source, source_reference.checksum.as_deref()).await? {
      CacheLookup::Hit(item) => return Ok(item),
      CacheLookup::Miss { cache_key, hash, guard } => (cache_key, hash, guard),
    };

    self.ensure_can_set_up(source_reference)?;

    // stamp a local source *before* reading it, so an edit during our read is
    // caught next run (the stored stamp predates the bytes we compile). Remote
    // sources can't change underneath us and don't get stamps.
    let primary_stamp = source_reference.path_source.maybe_local_path().and_then(|p| self.stamp_for(p));

    // get bytes (resolved_source may differ from the original due to redirects)
    let (file_bytes, resolved_source) = match &source_reference.path_source {
      PathSource::Remote(remote) => {
        let (url, file) = self.downloader.download_file_err_404(&remote.url, DownloadOptions::default()).await?;
        (file.content, PathSource::new_remote(url.into_owned()))
      }
      PathSource::Local(local) => {
        let bytes = self.environment.read_file_bytes(&local.path)?;
        (bytes, source_reference.path_source.clone())
      }
      PathSource::Npm(_) => return Err(PluginCacheErrorKind::UnexpectedNpmPlugin.into_box()),
    };

    self
      .verify_and_store_plugin(VerifyAndStoreOptions {
        source_reference,
        cache_key: &cache_key,
        hash: &hash,
        file_bytes,
        resolved_source,
        primary_stamp,
        manifest_executable: None,
      })
      .await
  }

  /// Gets a process plugin from a local manifest (plugin.json), which may
  /// reference the executable for the current platform instead of a zip file.
  /// The manifest is read before looking it up in the cache because a cache
  /// entry is for the executable it was set up with.
  async fn get_local_manifest_plugin(&self, source_reference: &PluginSourceReference, manifest_path: &Path) -> Result<PluginCacheItem, PluginCacheError> {
    // stamp it *before* reading it, so an edit during the read is caught next run
    let primary_stamp = self.stamp_for(manifest_path);
    let file_bytes = self.environment.read_file_bytes(manifest_path)?;
    let manifest_executable = get_local_manifest_executable(&source_reference.path_source, &file_bytes, &self.environment);
    let executable_path = manifest_executable.as_ref().map(|executable| executable.path.as_path());
    let (cache_key, hash, _setup_guard) = match self
      .lookup_or_lock_with_executable(&source_reference.path_source, source_reference.checksum.as_deref(), executable_path)
      .await?
    {
      CacheLookup::Hit(item) => return Ok(item),
      CacheLookup::Miss { cache_key, hash, guard } => (cache_key, hash, guard),
    };

    self.ensure_can_set_up(source_reference)?;

    self
      .verify_and_store_plugin(VerifyAndStoreOptions {
        source_reference,
        cache_key: &cache_key,
        hash: &hash,
        file_bytes,
        resolved_source: source_reference.path_source.clone(),
        primary_stamp,
        manifest_executable,
      })
      .await
  }

  /// Gets a process plugin that's referenced by the path of its executable,
  /// which is run in place. It's already on the file system, so a checksum is
  /// only verified when one is provided (ex. a path in the Nix store changes
  /// whenever it's rebuilt).
  async fn get_local_executable_plugin(&self, source_reference: &PluginSourceReference, executable_path: &Path) -> Result<PluginCacheItem, PluginCacheError> {
    let (cache_key, hash, _setup_guard) = match self
      .lookup_or_lock_with_executable(&source_reference.path_source, source_reference.checksum.as_deref(), Some(executable_path))
      .await?
    {
      CacheLookup::Hit(item) => return Ok(item),
      CacheLookup::Miss { cache_key, hash, guard } => (cache_key, hash, guard),
    };

    self.ensure_can_set_up(source_reference)?;

    // stamp it *before* reading it, so a change during the read is caught next run
    let primary_stamp = self.stamp_for(executable_path);
    // the checksum is stored so an editor doesn't need to read it again to know what it approves
    let executable_checksum = get_file_sha256_checksum(&self.environment, executable_path)?;
    // the checksum may have been written in uppercase hex
    if let Some(checksum) = &source_reference.checksum
      && !executable_checksum.eq_ignore_ascii_case(checksum)
    {
      return Err(
        PluginCacheErrorKind::InvalidChecksum(VerifyChecksumError {
          actual: executable_checksum,
          expected: checksum.clone(),
        })
        .into_box(),
      );
    }

    let name = executable_path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    self
      .setup_and_store(SetupAndStoreOptions {
        hash: &hash,
        cache_key: &cache_key,
        resolved_source: &source_reference.path_source,
        file_bytes: Vec::new(),
        plugin_kind: PluginKind::Process,
        pre_resolved_executable: Some(npm_resolution::PreResolvedProcessPluginExecutable {
          name,
          // not known until it runs
          version: String::new(),
          executable_path: executable_path.to_path_buf(),
          location: NpmExecutableLocation::InPlace,
        }),
        // the executable is the plugin's own file, so there's nothing else to stamp
        local_stamps: primary_stamp.map(|stamp| vec![stamp]),
        executable_checksum: Some(executable_checksum),
        allows_unpinned_local_files: false,
      })
      .await
  }

  /// Computes `local_process_plugin_checksum` without the cache entry.
  fn compute_local_process_plugin_checksum(&self, source_reference: &PluginSourceReference) -> Option<String> {
    let path = source_reference.path_source.maybe_local_path()?.as_ref();
    let plugin_dir = path.parent();
    // each file is stat'd *before* it's read, so a change during the read is caught next time
    let stamp = |file: &Path| {
      if !self.environment.path_is_file(file) {
        return None;
      }
      let (len, modified) = self.file_size_and_mtime(file, plugin_dir)?;
      Some((len, to_unix_millis(modified)))
    };
    let mut files = vec![(path.to_path_buf(), stamp(path)?)];
    let mut manifest_checksum = None;
    if !source_reference.path_source.is_local_executable() {
      let manifest_bytes = self.environment.read_file_bytes(path).ok()?;
      manifest_checksum = Some(get_sha256_checksum(&manifest_bytes));
      if let Some(file) = get_local_manifest_unpinned_file(&source_reference.path_source, &manifest_bytes, &self.environment) {
        let file_stamp = stamp(&file)?;
        files.push((file, file_stamp));
      }
    }
    if let Some(cached) = self.local_process_plugin_checksums.lock().get(path)
      && cached.files == files
    {
      return Some(cached.checksum.clone());
    }
    let mut checksums = Vec::with_capacity(files.len());
    for (index, (file, _)) in files.iter().enumerate() {
      match &manifest_checksum {
        Some(checksum) if index == 0 => checksums.push(checksum.clone()),
        _ => checksums.push(get_file_sha256_checksum(&self.environment, file).ok()?),
      }
    }
    let checksum = checksums.join(":");
    self.local_process_plugin_checksums.lock().insert(
      path.to_path_buf(),
      LocalProcessPluginChecksum {
        files,
        checksum: checksum.clone(),
      },
    );
    Some(checksum)
  }

  fn ensure_can_set_up(&self, source_reference: &PluginSourceReference) -> Result<(), AutoInstallError> {
    if self.can_set_up(source_reference) {
      Ok(())
    } else {
      Err(not_installed_error())
    }
  }

  /// Shared tail of plugin setup once the file bytes are in hand: verifies the
  /// checksum, computes local stamps, and stores the cached entry.
  async fn verify_and_store_plugin(&self, options: VerifyAndStoreOptions<'_>) -> Result<PluginCacheItem, PluginCacheError> {
    let VerifyAndStoreOptions {
      source_reference,
      cache_key,
      hash,
      file_bytes,
      resolved_source,
      primary_stamp,
      manifest_executable,
    } = options;
    let plugin_kind = source_reference.plugin_kind().ok_or_else(|| {
      PluginCacheErrorKind::UnknownPluginKind {
        display: source_reference.display(),
      }
      .into_box()
    })?;

    // check checksum only if provided (not required for Wasm plugins and local process plugins)
    if let Some(checksum) = &source_reference.checksum {
      if let Err(err) = verify_sha256_checksum(&file_bytes, checksum) {
        return Err(PluginCacheErrorKind::InvalidChecksum(err).into_box());
      }
      // IMPORTANT: Pinning a manifest also pins what it references (ex. for remote
      // configuration that's extended with a checksum, which needs to pin its plugins).
      if plugin_kind == PluginKind::Process && !is_manifest_reference_pinned(&file_bytes, &self.environment) {
        return Err(
          PluginCacheErrorKind::PinnedManifestMissingChecksum {
            display: source_reference.path_source.display(),
          }
          .into_box(),
        );
      }
    } else if plugin_kind != PluginKind::Wasm && !source_reference.path_source.is_local() {
      return Err(
        PluginCacheErrorKind::MissingChecksum {
          display: source_reference.path_source.display(),
          actual: get_sha256_checksum(&file_bytes),
        }
        .into_box(),
      );
    }

    // the manifest's checksum pins the executable it references, which is run in place
    let pre_resolved_executable = match manifest_executable {
      Some(executable) => {
        if let Some(checksum) = &executable.checksum
          && let Err(err) = verify_file_sha256_checksum(&self.environment, &executable.path, checksum)?
        {
          return Err(
            PluginCacheErrorKind::InvalidManifestExecutableChecksum {
              path: executable.path.display().to_string(),
              manifest: source_reference.path_source.display(),
              err,
            }
            .into_box(),
          );
        }
        Some(npm_resolution::PreResolvedProcessPluginExecutable {
          name: executable.name,
          version: executable.version,
          executable_path: executable.path,
          location: NpmExecutableLocation::InPlace,
        })
      }
      None => None,
    };

    // a local source never redirects, so resolved_source == the stamped source;
    // a remote redirect stays remote and gets no stamps.
    let local_stamps = if resolved_source.is_local() {
      self.build_local_stamps(primary_stamp, &resolved_source, &file_bytes, plugin_kind, pre_resolved_executable.as_ref())
    } else {
      None
    };
    // what an editor approves running when it's not pinned by a checksum
    let executable_checksum = if plugin_kind == PluginKind::Process && source_reference.checksum.is_none() && resolved_source.is_local() {
      self.compute_local_process_plugin_checksum(source_reference)
    } else {
      None
    };

    self
      .setup_and_store(SetupAndStoreOptions {
        hash,
        cache_key,
        resolved_source: &resolved_source,
        file_bytes,
        plugin_kind,
        pre_resolved_executable,
        local_stamps,
        executable_checksum,
        // the config file references it, so it's the user's own file
        allows_unpinned_local_files: resolved_source.is_local(),
      })
      .await
  }

  /// Probes the cache for `source`; on a miss, acquires the per-source setup
  /// lock and probes again (the standard double-checked pattern). Centralizes
  /// the invariant that the lock key matches the key the entry is stored under.
  /// On `Miss` the returned guard must be held for the duration of the setup.
  async fn lookup_or_lock(&self, source: &PathSource, checksum: Option<&str>) -> Result<CacheLookup<TEnvironment>, PluginCacheError> {
    self.lookup_or_lock_with_executable(source, checksum, None).await
  }

  /// Like `lookup_or_lock`, but with the executable that a process plugin in
  /// node_modules resolves to there, which is a miss when the entry was set up
  /// with another one.
  async fn lookup_or_lock_with_executable(
    &self,
    source: &PathSource,
    checksum: Option<&str>,
    node_modules_executable: Option<&Path>,
  ) -> Result<CacheLookup<TEnvironment>, PluginCacheError> {
    let cache_key = self.compute_cache_key(source, checksum)?;
    let hash = entry_hash(&cache_key, self.signature());
    // a hit skips the checksum on purpose; it only matters when downloading
    // (see `compute_cache_key`)
    if let Some(item) = self.cached_item(source, &hash, &cache_key, node_modules_executable) {
      return Ok(CacheLookup::Hit(item));
    }
    let guard = self.fs_locks.lock(source).await;
    // re-check after acquiring the lock in case another process just set it up
    if let Some(item) = self.cached_item(source, &hash, &cache_key, node_modules_executable) {
      return Ok(CacheLookup::Hit(item));
    }
    Ok(CacheLookup::Miss { cache_key, hash, guard })
  }

  /// Sets up a freshly resolved plugin into the flat cache layout, writes its
  /// sidecar, and returns the cache item. Overwrites any existing entry for the
  /// same hash (e.g. a changed local file), so no explicit forget is needed.
  async fn setup_and_store(&self, options: SetupAndStoreOptions<'_>) -> Result<PluginCacheItem, PluginCacheError> {
    let SetupAndStoreOptions {
      hash,
      cache_key,
      resolved_source,
      file_bytes,
      plugin_kind,
      pre_resolved_executable,
      local_stamps,
      executable_checksum,
      allows_unpinned_local_files,
    } = options;
    self.environment.mk_dir_all(plugins_dir(&self.environment))?;
    let mut npm_executable_sub_path = None;
    let mut npm_executable_checksum = None;
    let mut node_modules_executable_path = None;
    if let Some(executable) = &pre_resolved_executable {
      match &executable.location {
        NpmExecutableLocation::NpmCache { tarball_checksum } => {
          let sub_path = executable
            .executable_path
            .strip_prefix(npm_cache_dir(&self.environment))
            .map_err(|err| PluginCacheErrorKind::ExecutableOutsideNpmCache(err).into_box())?;
          npm_executable_sub_path = Some(sub_path.to_string_lossy().into_owned());
          npm_executable_checksum = Some(tarball_checksum.clone());
        }
        NpmExecutableLocation::InPlace => {
          node_modules_executable_path = Some(executable.executable_path.to_string_lossy().into_owned());
        }
      }
    }
    let dest = SetupPluginDest {
      wasm_file_path: wasm_artifact_path(hash, &self.environment),
      process_dir_path: process_dir_path(hash, &self.environment),
    };
    let setup_result = setup_plugin(
      SetupPluginOptions {
        resolved_source,
        file_bytes,
        plugin_kind,
        pre_resolved_executable,
        allows_unpinned_local_files,
        dest: &dest,
      },
      &self.downloader,
    )
    .await?;

    let meta = PluginCacheMeta {
      source: cache_key.to_string(),
      signature: self.signature().to_string(),
      plugin_kind: setup_result.plugin_kind,
      created_time: self.environment.get_time_secs(),
      info: setup_result.plugin_info.clone(),
      executable_sub_path: setup_result.executable_sub_path,
      process_command: setup_result.process_command.clone(),
      npm_executable_sub_path,
      npm_executable_checksum,
      node_modules_executable_path,
      executable_checksum,
      local_stamps,
      config_file_matching: Vec::new(),
    };
    write_meta(hash, &meta, &self.environment)?;
    self.set_up_hashes.lock().insert(hash.to_string());

    Ok(PluginCacheItem {
      file_path: setup_result.file_path,
      info: setup_result.plugin_info,
      plugin_kind: setup_result.plugin_kind,
      was_set_up: true,
      process_command: setup_result.process_command,
    })
  }

  /// Reads the cached entry for `hash`, validating it belongs to `cache_key`
  /// (collision guard) and, for local sources, that the stamped source files
  /// are unchanged. Returns `None` on any miss.
  fn cached_item(&self, source: &PathSource, hash: &str, cache_key: &str, node_modules_executable: Option<&Path>) -> Option<PluginCacheItem> {
    let meta = self.cached_meta(source, hash, cache_key)?;
    if meta.node_modules_executable_path.as_deref().map(Path::new) != node_modules_executable {
      return None;
    }
    let file_path = meta.artifact_file_path(hash, &self.environment);
    Some(PluginCacheItem {
      file_path,
      info: meta.info,
      plugin_kind: meta.plugin_kind,
      // a hit may be for an entry set up earlier in this process (ex. by
      // `dprint add` warming the cache)
      was_set_up: self.set_up_hashes.lock().contains(hash),
      process_command: meta.process_command,
    })
  }

  /// Reads the sidecar of the plugin's cache entry when it's set up, without
  /// setting it up.
  fn set_up_meta(&self, source_reference: &PluginSourceReference) -> Option<PluginCacheMeta> {
    let path_source = self.cache_source_for_forget(&source_reference.path_source)?;
    let cache_key = self.compute_cache_key(&path_source, local_checksum(source_reference)).ok()?;
    let hash = entry_hash(&cache_key, self.signature());
    self.cached_meta(&path_source, &hash, &cache_key)
  }

  fn cached_meta(&self, source: &PathSource, hash: &str, cache_key: &str) -> Option<PluginCacheMeta> {
    let meta = read_meta(hash, &self.environment)?;
    if meta.source != cache_key {
      // different source hashed to the same filename — treat as a miss and let
      // the caller overwrite it
      return None;
    }
    if source.is_local() && !self.local_stamps_match(&meta) {
      return None;
    }
    if meta.npm_executable_sub_path.is_some() && !self.is_npm_executable_usable(&meta) {
      // the package in the npm cache is no longer the one that was verified
      // when setting the plugin up, so set the plugin up again
      return None;
    }
    Some(meta)
  }

  /// Whether every stamped local source file still matches (size + mtime). A
  /// missing or empty stamp set means we can't vouch for it → treat as changed.
  fn local_stamps_match(&self, meta: &PluginCacheMeta) -> bool {
    let Some(stamps) = &meta.local_stamps else {
      return false;
    };
    if stamps.is_empty() {
      return false;
    }
    // the first one is the plugin's own file, which the others are relative to
    let plugin_dir = Path::new(&stamps[0].path).parent();
    stamps.iter().all(|stamp| {
      self
        .file_size_and_mtime(&stamp.path, plugin_dir)
        .map(|(len, modified)| len == stamp.len && to_unix_millis(modified) == stamp.modified_ms)
        .unwrap_or(false)
    })
  }

  /// Builds the change-detection stamps for a local source from a `primary`
  /// stamp captured *before* its bytes were read (see the call sites). For a
  /// process plugin whose per-platform archive is a *local* file or whose
  /// executable is in node_modules, that's stamped too. Returns `None` if a file
  /// that needs a stamp couldn't be stat'd, which forces a re-setup next time.
  fn build_local_stamps(
    &self,
    primary: Option<LocalStamp>,
    source: &PathSource,
    plugin_bytes: &[u8],
    plugin_kind: PluginKind,
    pre_resolved_executable: Option<&npm_resolution::PreResolvedProcessPluginExecutable>,
  ) -> Option<Vec<LocalStamp>> {
    let mut stamps = vec![primary?];
    let plugin_dir = source.maybe_local_path().and_then(|path| path.as_ref().parent());
    match pre_resolved_executable {
      Some(executable) => match executable.location {
        NpmExecutableLocation::InPlace => stamps.push(self.stamp_in_dir_for(&executable.executable_path, plugin_dir)?),
        // what's in the npm cache is checked by its checksum instead
        NpmExecutableLocation::NpmCache { .. } => {}
      },
      None => {
        if plugin_kind == PluginKind::Process
          && let Some(archive_path) = self.resolve_local_per_platform_archive_path(source, plugin_bytes)
          && let Some(stamp) = self.stamp_in_dir_for(&archive_path, plugin_dir)
        {
          stamps.push(stamp);
        }
      }
    }
    Some(stamps)
  }

  /// Gets the stamp of a plugin's own file.
  fn stamp_for(&self, path: impl AsRef<Path>) -> Option<LocalStamp> {
    self.stamp_in_dir_for(&path, path.as_ref().parent())
  }

  /// Gets the stamp of a file of the plugin whose own file is in the directory.
  fn stamp_in_dir_for(&self, path: impl AsRef<Path>, plugin_dir: Option<&Path>) -> Option<LocalStamp> {
    let (len, modified) = self.file_size_and_mtime(&path, plugin_dir)?;
    Some(LocalStamp {
      path: path.as_ref().to_string_lossy().into_owned(),
      len,
      modified_ms: to_unix_millis(modified),
    })
  }

  /// Size + modification time of a local file via sys_traits, or `None` if it
  /// can't be stat'd. The cheap stat that backs local cache-change detection.
  /// The directory is the one of the plugin's own file.
  fn file_size_and_mtime(&self, path: impl AsRef<Path>, plugin_dir: Option<&Path>) -> Option<(u64, SystemTime)> {
    let path = path.as_ref();
    // IMPORTANT: Looking it up contacts the machine it's on, which may be another one (ex. the local per-platform
    // archive of a process plugin that a `git pull` replaced with a symlink to a share, or one that was on a share
    // when it was set up before, which the config's resolution doesn't check), which then has no stamp, so it's set
    // up again, where `resolve_local_per_platform_archive_path` checks the archive. So it's checked against where
    // the plugin's own file is and not where it is itself, which would always be its own share. The plugin's own
    // path is checked by the config's resolution on every request (see `resolve_url_or_file_path_to_path_source`).
    self
      .environment
      .download_policy()
      .ensure_allows_path(&self.environment, path, plugin_dir)
      .ok()?;
    let metadata = self.environment.fs_metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
  }

  /// If `plugin_bytes` is a parseable process-plugin manifest whose per-platform
  /// reference resolves to a local file (relative path / `file://`), returns
  /// that file's path. `None` for non-local references, parse failures, or a
  /// missing platform entry — callers fall back to a primary-only stamp and the
  /// real setup surfaces any error with better context.
  fn resolve_local_per_platform_archive_path(&self, source: &PathSource, plugin_bytes: &[u8]) -> Option<PathBuf> {
    let plugin_file = parse_process_plugin_file(plugin_bytes).ok()?;
    let os_path = get_process_plugin_os_path(&plugin_file, &self.environment).ok()?;
    // an `npm:` reference is handled via pre_resolved_executable; an http(s) one is
    // fetched fresh during setup. we only stamp *local* references.
    if os_path.reference.starts_with("npm:") || os_path.reference.starts_with("http://") || os_path.reference.starts_with("https://") {
      return None;
    }
    let resolved = resolve_url_or_file_path_to_path_source(&os_path.reference, &source.parent(), &self.environment).ok()?;
    match resolved {
      PathSource::Local(local) => Some(local.path.into_path_buf()),
      _ => None,
    }
  }

  /// Resolves the npm registry of a package, which errors when it isn't known
  /// until an `.npmrc` file that can't be read without asking the user is read
  /// (see `NpmrcChain::load`).
  pub(super) fn resolve_registry(&self, package_name: &str, start_dir: Option<&Path>) -> Result<npm_resolution::NpmRegistryResolution, UntrustedDownloadError> {
    let key = RegistryUrlKey {
      package_name: package_name.to_string(),
      start_dir: start_dir.map(|p| p.to_path_buf()),
    };
    if let Some(info) = self.registry_cache.lock().get(&key) {
      return Ok(info.clone());
    }
    let info = self.npmrc_chain(start_dir).registry_for_package(package_name, &self.environment)?;
    self.registry_cache.lock().insert(key, info.clone());
    Ok(info)
  }

  fn npmrc_chain(&self, start_dir: Option<&Path>) -> Arc<npm_resolution::NpmrcChain> {
    let key = start_dir.map(|p| p.to_path_buf());
    if let Some(chain) = self.npmrc_cache.lock().get(&key) {
      return chain.clone();
    }
    // loaded outside the lock since it does file I/O. a concurrent caller may
    // load the same files — harmless since the result is deterministic.
    let chain = Arc::new(npm_resolution::NpmrcChain::load(start_dir, &self.environment));
    // one with a file that wasn't read is loaded again in case reading it was allowed since
    if !chain.has_unread_files() {
      self.npmrc_cache.lock().insert(key, chain.clone());
    }
    chain
  }

  pub(super) fn resolve_registry_url(&self, package_name: &str, start_dir: Option<&Path>) -> Result<String, UntrustedDownloadError> {
    Ok(self.resolve_registry(package_name, start_dir)?.url)
  }

  /// The stable cache key string for a source (`remote:<url>`, `local:<path>`,
  /// or `npm:<registry>#<name>@<ver>/<path>`). Hashed into the entry's filename
  /// and stored in the sidecar for collision detection.
  ///
  /// Entries are keyed purely per-source: the same plugin referenced two ways
  /// (e.g. a remote url and an npm specifier) is cached twice, by design — the
  /// flat layout trades a little duplicate disk for not needing to know a
  /// plugin's name@version before setting it up.
  ///
  /// The checksum is deliberately not part of the key. It only verifies the
  /// bytes when a plugin is downloaded, and a cached entry was already verified
  /// then, so changing or removing it doesn't need to bust the cache.
  fn compute_cache_key(&self, path_source: &PathSource, checksum: Option<&str>) -> Result<String, PluginCacheError> {
    Ok(match path_source {
      PathSource::Remote(remote_source) => format!("remote:{}", remote_source.url.as_str()),
      PathSource::Local(local_source) => {
        let absolute_path = self.environment.canonicalize(&local_source.path)?;
        match checksum {
          // IMPORTANT: A cache hit skips the checksum, so a reference with one doesn't use
          // what was set up for the same file without it (ex. a manifest whose entries
          // don't have checksums, which a pinned manifest needs).
          Some(checksum) => format!("local:{}@{}", absolute_path.to_string_lossy(), checksum.to_ascii_lowercase()),
          None => format!("local:{}", absolute_path.to_string_lossy()),
        }
      }
      PathSource::Npm(npm_source) => {
        // only versioned npm specifiers use the npm cache key — unversioned ones
        // are mapped to local paths before reaching here (see
        // `get_plugin_cache_item` / `cache_source_for_forget`). include the
        // resolved registry (private vs public mirror) and the specifier path (a
        // single package can ship plugin.wasm and plugin.json) so distinct
        // specifiers don't share an entry.
        let Some(version) = npm_source.specifier.version.as_deref() else {
          return Err(
            PluginCacheErrorKind::UnversionedNpmCacheKey {
              specifier: npm_source.specifier.display(),
            }
            .into_box(),
          );
        };
        let start_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
        let registry = self.resolve_registry_url(&npm_source.specifier.name, start_dir)?;
        format!("npm:{}#{}@{}/{}", registry, npm_source.specifier.name, version, npm_source.specifier.path,)
      }
    })
  }
}

/// Gets the SHA-256 checksum of a file without reading it into memory, which
/// only reads as much as the size it reports so that a file that never stops
/// being read (ex. in `/proc`) can't hang or exhaust memory.
fn get_file_sha256_checksum(environment: &impl Environment, path: &Path) -> std::io::Result<String> {
  use sha2::Digest;
  use sys_traits::FsFileMetadata;
  use sys_traits::FsMetadataValue;
  use sys_traits::FsOpen;
  let file = environment.fs_open(path, &sys_traits::OpenOptions::new_read())?;
  let len = file.fs_file_metadata()?.len();
  let mut hasher = sha2::Sha256::new();
  // a larger buffer than io::copy's makes this faster than reading it whole
  let mut reader = std::io::BufReader::with_capacity(256 * 1024, std::io::Read::take(file, len));
  std::io::copy(&mut reader, &mut hasher)?;
  Ok(format!("{:x}", hasher.finalize()))
}

/// Verifies the SHA-256 checksum of a file like `get_file_sha256_checksum`.
fn verify_file_sha256_checksum(environment: &impl Environment, path: &Path, checksum: &str) -> std::io::Result<Result<(), VerifyChecksumError>> {
  let actual = get_file_sha256_checksum(environment, path)?;
  // the checksum may have been written in uppercase hex
  Ok(if actual.eq_ignore_ascii_case(checksum) {
    Ok(())
  } else {
    Err(VerifyChecksumError {
      actual,
      expected: checksum.to_string(),
    })
  })
}

/// Gets the checksum of a plugin that's a local file, which is part of its
/// cache key (see `PluginCache::compute_cache_key`). An npm specifier without a
/// version that's resolved to a file in node_modules doesn't have one.
fn local_checksum(source_reference: &PluginSourceReference) -> Option<&str> {
  match &source_reference.path_source {
    PathSource::Local(_) => source_reference.checksum.as_deref(),
    PathSource::Remote(_) | PathSource::Npm(_) => None,
  }
}

/// The checksum of a local process plugin's files along with their paths,
/// sizes, and modification times when they were read, which tell whether they
/// changed since (see `PluginCache::local_process_plugin_checksum`).
struct LocalProcessPluginChecksum {
  files: Vec<(PathBuf, (u64, u64))>,
  checksum: String,
}

#[derive(Hash, PartialEq, Eq)]
struct RegistryUrlKey {
  package_name: String,
  start_dir: Option<PathBuf>,
}

/// Result of [`PluginCache::lookup_or_lock`]: either a ready cache hit, or a
/// miss carrying the key/hash plus the held setup lock so the caller can set up.
enum CacheLookup<TEnvironment: Environment> {
  Hit(PluginCacheItem),
  Miss {
    cache_key: String,
    hash: String,
    guard: CacheFsLockGuard<TEnvironment>,
  },
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironment;
  use crate::plugins::PluginSourceReference;
  use crate::test_helpers::WASM_PLUGIN_0_1_0_BYTES;
  use crate::test_helpers::WASM_PLUGIN_BYTES;
  use crate::utils::NpmSpecifier;
  use pretty_assertions::assert_eq;
  use std::path::PathBuf;

  type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

  #[test]
  fn should_not_look_up_a_stamped_archive_on_another_machine_in_the_editors() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    environment.write_file("/repo/plugin.json", "{}").unwrap();
    let network_path = if cfg!(windows) {
      r"\\server\share\plugin.zip"
    } else {
      "/net/server/share/plugin.zip"
    };
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let mut meta = make_wasm_meta("local:/repo/plugin.json", "plugin", "1.0.0", &environment);
    let plugin_stamp = plugin_cache.stamp_for("/repo/plugin.json").unwrap();
    meta.local_stamps = Some(vec![
      plugin_stamp,
      LocalStamp {
        path: "/repo/plugin.zip".to_string(),
        len: 0,
        modified_ms: 0,
      },
    ]);
    // ex. a `git pull` replaced the local per-platform archive of a process plugin with a symlink to a share
    environment.symlink(network_path, "/repo/plugin.zip").unwrap();
    // so it's set up again rather than looked up
    assert!(!plugin_cache.local_stamps_match(&meta));
    assert_eq!(environment.stat_count("/repo/plugin.zip"), 0);

    // nor one that was on a share when it was set up before (ex. by the cli)
    meta.local_stamps.as_mut().unwrap()[1].path = network_path.to_string();
    assert!(!plugin_cache.local_stamps_match(&meta));
    assert_eq!(environment.stat_count(network_path), 0);
  }

  #[test]
  fn npm_executable_usable_with_uppercase_checksum() {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let package_dir = npm_cache_dir(&environment).join("registry.npmjs.org").join("bin@0.1.0");
    environment.mk_dir_all(&package_dir).unwrap();
    environment
      .write_file(package_dir.join(".dprint-npm-meta.json"), r#"{ "tarballChecksum": "abc" }"#)
      .unwrap();
    environment.write_file(package_dir.join("plugin"), "").unwrap();
    let mut meta = make_wasm_meta("npm:plugin@1.0.0/plugin.json", "plugin", "1.0.0", &environment);
    meta.plugin_kind = PluginKind::Process;
    meta.npm_executable_sub_path = Some("registry.npmjs.org/bin@0.1.0/plugin".to_string());
    // ex. a checksum in the plugin's file that's in uppercase hex
    meta.npm_executable_checksum = Some("ABC".to_string());
    assert!(plugin_cache.is_npm_executable_usable(&meta));

    meta.npm_executable_checksum = Some("other".to_string());
    assert!(!plugin_cache.is_npm_executable_usable(&meta));
  }

  #[test]
  fn local_process_plugin_checksum_only_reads_regular_files() {
    let environment = TestEnvironment::new();
    let path = format!("/bin/{}", crate::test_helpers::process_plugin_binary_filename());
    environment.mk_dir_all("/bin").unwrap();
    environment.write_file(&path, "a").unwrap();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin = PluginSourceReference::new_local(&path);
    assert_eq!(plugin_cache.local_process_plugin_checksum(&plugin), Some(get_sha256_checksum(b"a")));
    // it's read again when it changes
    environment.write_file(&path, "bc").unwrap();
    assert_eq!(plugin_cache.local_process_plugin_checksum(&plugin), Some(get_sha256_checksum(b"bc")));
    // ex. a device like /dev/zero would never finish being read
    environment.remove_file(&path).unwrap();
    environment.mk_dir_all(&path).unwrap();
    assert_eq!(plugin_cache.local_process_plugin_checksum(&plugin), None);
  }

  #[test]
  fn local_process_plugin_checksum_includes_unpinned_file_of_manifest() {
    let environment = TestEnvironment::new();
    let binary_name = crate::test_helpers::process_plugin_binary_filename();
    let entry = format!(r#"{{ "reference": "./{binary_name}" }}"#);
    let manifest = format!(
      r#"{{ "schemaVersion": 2, "name": "p", "version": "0.1.0", "linux-x86_64": {entry}, "linux-aarch64": {entry}, "darwin-x86_64": {entry}, "darwin-aarch64": {entry}, "windows-x86_64": {entry}, "windows-aarch64": {entry} }}"#
    );
    environment.mk_dir_all("/plugins").unwrap();
    environment.write_file("/plugins/plugin.json", &manifest).unwrap();
    environment.write_file(format!("/plugins/{binary_name}"), "a").unwrap();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin = PluginSourceReference::new_local("/plugins/plugin.json");
    let manifest_checksum = get_sha256_checksum(manifest.as_bytes());
    assert_eq!(
      plugin_cache.local_process_plugin_checksum(&plugin),
      Some(format!("{}:{}", manifest_checksum, get_sha256_checksum(b"a")))
    );
    environment.write_file(format!("/plugins/{binary_name}"), "bc").unwrap();
    assert_eq!(
      plugin_cache.local_process_plugin_checksum(&plugin),
      Some(format!("{}:{}", manifest_checksum, get_sha256_checksum(b"bc")))
    );
  }

  #[test]
  fn file_sha256_checksum_reads_the_file() {
    let environment = TestEnvironment::new();
    environment.write_file("/file", "abc").unwrap();
    assert_eq!(get_file_sha256_checksum(&environment, Path::new("/file")).unwrap(), get_sha256_checksum(b"abc"));
    environment.write_file("/file", "").unwrap();
    assert_eq!(get_file_sha256_checksum(&environment, Path::new("/file")).unwrap(), get_sha256_checksum(b""));
  }

  fn make_wasm_meta(cache_key: &str, name: &str, version: &str, environment: &TestEnvironment) -> PluginCacheMeta {
    PluginCacheMeta {
      source: cache_key.to_string(),
      signature: current_signature(environment),
      plugin_kind: PluginKind::Wasm,
      created_time: 0,
      info: ReceivedPluginInfo {
        name: name.to_string(),
        version: version.to_string(),
        config_key: "test".to_string(),
        help_url: "help".to_string(),
        config_schema_url: "schema".to_string(),
        update_url: None,
        supports_range_formatting: None,
        skip_stable_format: false,
        allow_plugin_override_config: None,
      },
      executable_sub_path: None,
      process_command: None,
      npm_executable_sub_path: None,
      npm_executable_checksum: None,
      node_modules_executable_path: None,
      executable_checksum: None,
      local_stamps: None,
      config_file_matching: Vec::new(),
    }
  }

  #[tokio::test]
  async fn should_download_remote_file() -> Result<()> {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://plugins.dprint.dev/test.wasm", WASM_PLUGIN_BYTES);
    environment.set_cpu_arch("aarch64");

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test.wasm");
    let cache_key = plugin_cache.compute_cache_key(&plugin_source.path_source, plugin_source.checksum.as_deref())?;
    let hash = entry_hash(&cache_key, &current_signature(&environment));
    let expected_file_path = wasm_artifact_path(&hash, &environment);

    let file_path = plugin_cache.get_plugin_cache_item(&plugin_source).await?.file_path;
    assert_eq!(file_path, expected_file_path);
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling https://plugins.dprint.dev/test.wasm"]);

    // a second request is a cache hit — no recompile
    let file_path = plugin_cache.get_plugin_cache_item(&plugin_source).await?.file_path;
    assert_eq!(file_path, expected_file_path);
    assert!(environment.take_stderr_messages().is_empty());

    // the sidecar is written next to the artifact, no global manifest
    let meta = read_meta(&hash, &environment).unwrap();
    assert_eq!(meta.source, cache_key);
    assert_eq!(meta.plugin_kind, PluginKind::Wasm);
    assert_eq!(meta.info.name, "test-plugin");
    assert_eq!(meta.info.version, "0.2.0");
    assert_eq!(meta.local_stamps, None); // remote is content-pinned
    assert!(environment.path_exists(&expected_file_path));
    assert!(!environment.path_exists(&environment.get_cache_dir().join("plugin-cache-manifest.json")));

    // forget removes both the artifact and the sidecar
    plugin_cache.forget(&plugin_source).await.unwrap();
    assert!(!environment.path_exists(&file_path));
    assert!(read_meta(&hash, &environment).is_none());

    Ok(())
  }

  #[tokio::test]
  async fn should_only_store_the_file_matching_of_a_config_file_when_it_changed() -> Result<()> {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://plugins.dprint.dev/test.wasm", WASM_PLUGIN_BYTES);
    environment.set_cpu_arch("aarch64");
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test.wasm");
    plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    environment.take_stderr_messages();
    let hash = entry_hash(
      &plugin_cache.compute_cache_key(&plugin_source.path_source, plugin_source.checksum.as_deref())?,
      plugin_cache.signature(),
    );
    let stored_configs = || {
      read_meta(&hash, &environment)
        .unwrap()
        .config_file_matching
        .into_iter()
        .map(|entry| entry.config)
        .collect::<Vec<_>>()
    };
    let matching = |extension: &str| FileMatchingInfo {
      file_extensions: vec![extension.to_string()],
      file_names: Vec::new(),
      additive: false,
    };

    plugin_cache.store_file_matching_info(&plugin_source, "a", &matching("ts")).await?;
    plugin_cache.store_file_matching_info(&plugin_source, "b", &matching("ts")).await?;
    assert_eq!(stored_configs(), ["b", "a"]);
    // resolving a config file again with the same files matched doesn't write it (which would move it to the front)
    plugin_cache.store_file_matching_info(&plugin_source, "a", &matching("ts")).await?;
    assert_eq!(stored_configs(), ["b", "a"]);
    plugin_cache.store_file_matching_info(&plugin_source, "a", &matching("js")).await?;
    assert_eq!(stored_configs(), ["a", "b"]);
    assert_eq!(plugin_cache.get_last_file_matching_info(&plugin_source, "a"), Some(matching("js")));

    // the entry that storing another config file would drop next is kept by moving it to the front
    for i in 0..MAX_FILE_MATCHING_CONFIG_FILES - 2 {
      plugin_cache
        .store_file_matching_info(&plugin_source, &format!("other{}", i), &matching("ts"))
        .await?;
    }
    assert_eq!(stored_configs().len(), MAX_FILE_MATCHING_CONFIG_FILES);
    assert_eq!(stored_configs().last().map(|config| config.as_str()), Some("b"));
    plugin_cache.store_file_matching_info(&plugin_source, "b", &matching("ts")).await?;
    assert_eq!(stored_configs().first().map(|config| config.as_str()), Some("b"));
    assert_eq!(stored_configs().len(), MAX_FILE_MATCHING_CONFIG_FILES);
    Ok(())
  }

  #[tokio::test]
  async fn resolve_remote_for_add_returns_checksum_and_warms_cache() -> Result<()> {
    let environment = TestEnvironment::new();
    environment.set_cpu_arch("aarch64");
    environment.add_remote_file("https://plugins.dprint.dev/test.wasm", WASM_PLUGIN_BYTES);
    let expected = crate::utils::get_sha256_checksum(WASM_PLUGIN_BYTES);
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test.wasm");

    let checksum = plugin_cache.resolve_remote_for_add(&plugin_source).await?;
    assert_eq!(checksum, expected);
    // it compiled while warming the cache
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling https://plugins.dprint.dev/test.wasm"]);

    // the later resolve is a pure cache hit — no recompile
    let item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(item.info.name, "test-plugin");
    assert!(environment.take_stderr_messages().is_empty(), "resolve should have been a cache hit");
    Ok(())
  }

  #[tokio::test]
  async fn resolve_npm_for_add_detects_path_checksums_and_warms_cache() -> Result<()> {
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.set_cpu_arch("aarch64");
    let packument = serde_json::json!({
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let expected = crate::utils::get_sha256_checksum(&tarball);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.0.0.tgz", tarball);
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    // pathless specifier → kind detected from the package
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };

    let resolution = plugin_cache.resolve_npm_for_add(&specifier, false, None).await?;
    assert_eq!(resolution.plugin_kind, PluginKind::Wasm);
    assert_eq!(resolution.path, "plugin.wasm");
    assert_eq!(resolution.checksum, expected);
    let _ = environment.take_stderr_messages();

    // the config entry the caller would write now resolves as a cache hit
    let reference = crate::plugins::parse_plugin_source_reference(
      &format!("npm:foo@1.0.0@{}", expected),
      &PathSource::new_local(crate::environment::CanonicalizedPathBuf::new_for_testing("/dprint.json")),
      &environment,
    )?;
    let item = plugin_cache.get_plugin_cache_item(&reference).await?;
    assert_eq!(item.info.name, "test-plugin");
    assert!(environment.take_stderr_messages().is_empty(), "resolve should have been a cache hit");
    Ok(())
  }

  #[tokio::test]
  async fn should_cache_local_file() -> Result<()> {
    let environment = TestEnvironment::new();
    let original_file_path = PathBuf::from("/test.wasm");
    environment.write_file_bytes(&original_file_path, &WASM_PLUGIN_BYTES).unwrap();

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference::new_local(original_file_path.clone());
    let cache_key = plugin_cache.compute_cache_key(&plugin_source.path_source, plugin_source.checksum.as_deref())?;
    let hash = entry_hash(&cache_key, &current_signature(&environment));
    let expected_file_path = wasm_artifact_path(&hash, &environment);

    let file_path = plugin_cache.get_plugin_cache_item(&plugin_source).await?.file_path;
    assert_eq!(file_path, expected_file_path);
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling /test.wasm"]);

    // cache hit on repeat; stamps were recorded for the local file
    let item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(item.file_path, expected_file_path);
    assert!(environment.take_stderr_messages().is_empty());
    let meta = read_meta(&hash, &environment).unwrap();
    let stamps = meta.local_stamps.clone().unwrap();
    assert_eq!(stamps.len(), 1);
    assert_eq!(stamps[0].path, "/test.wasm");

    // changing the file invalidates the cache and recompiles. The artifact keeps
    // the same hash-derived filename (overwritten in place — no churn).
    environment.write_file_bytes(&original_file_path, &WASM_PLUGIN_0_1_0_BYTES).unwrap();
    let item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(item.file_path, expected_file_path);
    assert_eq!(item.info.version, "0.1.0");
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling /test.wasm"]);

    // forget removes it
    plugin_cache.forget(&plugin_source).await.unwrap();
    assert!(!environment.path_exists(&file_path));
    assert!(read_meta(&hash, &environment).is_none());

    Ok(())
  }

  #[tokio::test]
  async fn local_plugin_invalidates_on_mtime_change_only() -> Result<()> {
    // identical bytes rewritten at a later time → same size, newer mtime. Proves
    // mtime alone invalidates, independent of size.
    let environment = TestEnvironment::new();
    environment.set_fs_time(1000);
    let path = PathBuf::from("/test.wasm");
    environment.write_file_bytes(&path, &WASM_PLUGIN_BYTES).unwrap();

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let source = PluginSourceReference::new_local(path.clone());
    plugin_cache.get_plugin_cache_item(&source).await?;
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling /test.wasm"]);

    // rewrite the same bytes at a newer time
    environment.set_fs_time(2000);
    environment.write_file_bytes(&path, &WASM_PLUGIN_BYTES).unwrap();
    plugin_cache.get_plugin_cache_item(&source).await?;
    assert_eq!(environment.take_stderr_messages(), vec!["Compiling /test.wasm"]);

    // no change now → cache hit
    plugin_cache.get_plugin_cache_item(&source).await?;
    assert!(environment.take_stderr_messages().is_empty());

    Ok(())
  }

  #[tokio::test]
  async fn forget_removes_npm_extract_dir_and_artifact() -> Result<()> {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));

    let specifier = NpmSpecifier {
      name: "@dprint/test".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(specifier.clone(), None),
      checksum: None,
    };

    // seed the npm extract dir and the compiled artifact + sidecar as if a
    // previous resolve had run
    let extract_dir = environment.get_cache_dir().join("npm/registry.npmjs.org/@dprint/test@1.0.0");
    environment.mk_dir_all(&extract_dir).unwrap();
    environment.write_file(&extract_dir.join("plugin.wasm"), "fake").unwrap();

    // and the per-platform package a process plugin's executable is run from
    let executable_dir = environment.get_cache_dir().join("npm").join("registry.npmjs.org").join("test-bin@1.0.0");
    environment.mk_dir_all(&executable_dir).unwrap();
    environment.write_file(&executable_dir.join("bin"), "fake").unwrap();

    let cache_key = plugin_cache.compute_cache_key(&plugin_source.path_source, plugin_source.checksum.as_deref())?;
    let hash = entry_hash(&cache_key, &current_signature(&environment));
    let artifact = wasm_artifact_path(&hash, &environment);
    environment.mk_dir_all(plugins_dir(&environment)).unwrap();
    environment.write_file(&artifact, "compiled").unwrap();
    let mut meta = make_wasm_meta(&cache_key, "test-plugin", "1.0.0", &environment);
    meta.npm_executable_sub_path = Some("registry.npmjs.org/test-bin@1.0.0/bin".to_string());
    write_meta(&hash, &meta, &environment)?;

    plugin_cache.forget(&plugin_source).await?;

    assert!(!environment.path_exists(&extract_dir));
    assert!(!environment.path_exists(&executable_dir));
    assert!(!environment.path_exists(&artifact));
    assert!(read_meta(&hash, &environment).is_none());
    Ok(())
  }

  #[tokio::test]
  async fn forget_unversioned_npm_removes_node_modules_entry() -> Result<()> {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));

    // simulate a node_modules layout so find_npm_plugin_local_path resolves
    let plugin_path = environment.cwd().join("node_modules").join("foo").join("plugin.wasm");
    environment.mk_dir_all(plugin_path.parent().unwrap()).unwrap();
    environment.write_file_bytes(&plugin_path, b"wasm").unwrap();
    let canonical = environment.canonicalize(&plugin_path).unwrap();
    let local_source = PathSource::new_local(canonical.clone());

    // unversioned npm: the resolve flow stores the entry under the local path
    // key, so forget must translate to find it
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: None,
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    let cache_key = plugin_cache.compute_cache_key(&local_source, None)?;
    let hash = entry_hash(&cache_key, &current_signature(&environment));
    environment.mk_dir_all(plugins_dir(&environment)).unwrap();
    write_meta(&hash, &make_wasm_meta(&cache_key, "foo-plugin", "1.0.0", &environment), &environment)?;
    assert!(read_meta(&hash, &environment).is_some());

    plugin_cache.forget(&plugin_source).await?;

    assert!(read_meta(&hash, &environment).is_none());
    Ok(())
  }

  #[tokio::test]
  async fn forget_unversioned_npm_with_missing_node_modules_is_noop() -> Result<()> {
    // a user deletes node_modules between dprint runs. The resolver will then
    // call forget on the original unversioned npm reference. Without a local
    // path we have no entry to remove, so forget should be a no-op instead of
    // surfacing the internal "unversioned npm" cache-key error.
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));

    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "missing".to_string(),
          version: None,
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    plugin_cache.forget(&plugin_source).await?;
    Ok(())
  }

  #[tokio::test]
  async fn cache_key_distinguishes_specifier_paths() -> Result<()> {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let key = |path: &str| {
      let ps = PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: Some("1.0.0".to_string()),
          path: path.to_string(),
        },
        None,
      );
      plugin_cache.compute_cache_key(&ps, None).unwrap()
    };
    // same name@version, different plugin file → distinct cache keys/entries
    assert_ne!(key("plugin.wasm"), key("plugin.json"));
    Ok(())
  }

  #[tokio::test]
  async fn cache_key_rejects_unversioned_npm() {
    // unversioned npm specifiers are mapped to a local path before they reach
    // the cache-key code; if that's ever skipped we want a loud error rather
    // than silently bucketing all unversioned specifiers into one entry.
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let ps = PathSource::new_npm(
      NpmSpecifier {
        name: "foo".to_string(),
        version: None,
        path: "plugin.wasm".to_string(),
      },
      None,
    );
    let err = plugin_cache.compute_cache_key(&ps, None).unwrap_err();
    assert!(err.to_string().contains("unversioned npm specifier"), "got: {err}");
  }

  #[tokio::test]
  async fn cache_key_includes_registry() -> Result<()> {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let ps = PathSource::new_npm(
      NpmSpecifier {
        name: "foo".to_string(),
        version: Some("1.0.0".to_string()),
        path: "plugin.wasm".to_string(),
      },
      None,
    );
    let default_key = plugin_cache.compute_cache_key(&ps, None)?;

    // a cache pointed at a private registry resolves to a different key
    environment.set_env_var("NPM_CONFIG_REGISTRY", Some("https://private.example.com"));
    let private_cache = PluginCache::new(Downloader::for_testing(&environment));
    let private_key = private_cache.compute_cache_key(&ps, None)?;
    assert_ne!(default_key, private_key);
    Ok(())
  }

  #[tokio::test]
  async fn local_process_plugin_stamps_include_local_archive() {
    // A process plugin whose plugin.json references a *local* archive (relative
    // path / file://) must stamp that archive too, so editing it without
    // touching plugin.json still invalidates the cache.
    let environment = TestEnvironment::new();

    let zip_bytes_v1: &[u8] = b"zip-v1";
    let zip_bytes_v2: &[u8] = b"zip-v2-different";
    let zip_checksum = get_sha256_checksum(zip_bytes_v1);
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "p",
  "version": "0.1.0",
  "linux-x86_64": {{ "reference": "./bin.zip", "checksum": "{zip_checksum}" }},
  "linux-aarch64": {{ "reference": "./bin.zip", "checksum": "{zip_checksum}" }},
  "darwin-x86_64": {{ "reference": "./bin.zip", "checksum": "{zip_checksum}" }},
  "darwin-aarch64": {{ "reference": "./bin.zip", "checksum": "{zip_checksum}" }},
  "windows-x86_64": {{ "reference": "./bin.zip", "checksum": "{zip_checksum}" }},
  "windows-aarch64": {{ "reference": "./bin.zip", "checksum": "{zip_checksum}" }}
}}"#,
    );
    let plugin_json_path = PathBuf::from("/pkg/plugin.json");
    let archive_path = PathBuf::from("/pkg/bin.zip");
    environment.mk_dir_all("/pkg").unwrap();
    environment.write_file_bytes(&plugin_json_path, plugin_json.as_bytes()).unwrap();
    environment.write_file_bytes(&archive_path, zip_bytes_v1).unwrap();

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let source = PathSource::new_local(environment.canonicalize(&plugin_json_path).unwrap());
    let plugin_bytes = environment.read_file_bytes(&plugin_json_path).unwrap();

    // mirrors the real call sites: capture the primary stamp, then build
    let stamps = |kind, tarball: Option<&npm_resolution::PreResolvedProcessPluginExecutable>| {
      let primary = source.maybe_local_path().and_then(|p| plugin_cache.stamp_for(p));
      plugin_cache.build_local_stamps(primary, &source, &plugin_bytes, kind, tarball).unwrap()
    };

    // process plugin with a local archive → two stamps (plugin.json + bin.zip)
    let stamps_v1 = stamps(PluginKind::Process, None);
    assert_eq!(stamps_v1.len(), 2);

    // editing the archive changes the stamps — this is the regression guard
    environment.write_file_bytes(&archive_path, zip_bytes_v2).unwrap();
    let stamps_v2 = stamps(PluginKind::Process, None);
    assert_ne!(stamps_v1, stamps_v2);

    // with an executable in the npm cache the per-platform archive comes from npm, so
    // the local file on disk is irrelevant and is not stamped
    let dummy_executable = npm_resolution::PreResolvedProcessPluginExecutable {
      name: "p".to_string(),
      version: "0.1.0".to_string(),
      executable_path: PathBuf::new(),
      location: NpmExecutableLocation::NpmCache {
        tarball_checksum: String::new(),
      },
    };
    assert_eq!(stamps(PluginKind::Process, Some(&dummy_executable)).len(), 1);

    // wasm plugins only stamp the primary file
    assert_eq!(stamps(PluginKind::Wasm, None).len(), 1);
  }

  #[tokio::test]
  async fn npm_registry_resolve_caches_and_avoids_second_fetch() -> Result<()> {
    use crate::test_helpers::create_test_npm_tarball;

    let environment = TestEnvironment::new();

    let packument = serde_json::json!({
      "versions": {
        "1.0.0": {
          "dist": { "tarball": "https://registry.npmjs.org/some-plugin/-/some-plugin-1.0.0.tgz" }
        }
      }
    });
    let packument_url = "https://registry.npmjs.org/some-plugin";
    let tarball_url = "https://registry.npmjs.org/some-plugin/-/some-plugin-1.0.0.tgz";
    environment.add_remote_file_bytes(packument_url, packument.to_string().into_bytes());
    environment.add_remote_file_bytes(tarball_url, create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]));

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "some-plugin".to_string(),
          version: Some("1.0.0".to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    let cache_item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(cache_item.plugin_kind, PluginKind::Wasm);
    assert_eq!(cache_item.info.name, "test-plugin");
    assert_eq!(cache_item.info.version, "0.2.0");

    // tarball extracted under registry-host segment
    let extract_dir = environment.get_cache_dir().join("npm").join("registry.npmjs.org").join("some-plugin@1.0.0");
    assert!(environment.path_exists(&extract_dir.join("plugin.wasm")));

    // drain the wasm-compile log so it doesn't fail the drop check
    let _ = environment.take_stderr_messages();

    // poison the remote endpoints — a second resolve must hit the cache, not refetch
    environment.add_remote_file_error(packument_url, "must not be fetched again");
    environment.add_remote_file_error(tarball_url, "must not be fetched again");
    let cached = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(cached.info.name, "test-plugin");

    Ok(())
  }

  #[test]
  fn npm_registry_resolve_reads_npmrc_once_for_all_packages() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/home").unwrap();
    environment.mk_dir_all("/repo/sub").unwrap();
    environment.write_file("/repo/.npmrc", "@dprint:registry=https://dprint.example.com").unwrap();
    environment.write_file("/home/.npmrc", "https-proxy=http://proxy.corp:8080").unwrap();

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let start_dir = Some(std::path::Path::new("/repo/sub"));
    let typescript = plugin_cache.resolve_registry("@dprint/typescript", start_dir).unwrap();
    let json = plugin_cache.resolve_registry("@dprint/json", start_dir).unwrap();
    let unscoped = plugin_cache.resolve_registry("some-plugin", start_dir).unwrap();
    assert_eq!(typescript.url, "https://dprint.example.com");
    assert_eq!(json.url, "https://dprint.example.com");
    assert_eq!(unscoped.url, "https://registry.npmjs.org");
    assert_eq!(unscoped.proxy.as_ref().map(|p| p.url.as_str()), Some("http://proxy.corp:8080"));

    // the walk happened once for the three packages
    for path in ["/repo/sub/.npmrc", "/repo/.npmrc", "/.npmrc", "/home/.npmrc"] {
      assert_eq!(environment.file_read_count(path), 1, "{path}");
    }
  }

  #[tokio::test]
  async fn npm_node_modules_resolve_wasm_walks_up_from_subdir() -> Result<()> {
    let environment = TestEnvironment::new();
    // place the package at /node_modules/foo, but run from a nested cwd to
    // exercise the ancestor walk
    let pkg_dir = "/node_modules/foo";
    environment.mk_dir_all(pkg_dir).unwrap();
    environment
      .write_file_bytes(&PathBuf::from(pkg_dir).join("plugin.wasm"), WASM_PLUGIN_BYTES)
      .unwrap();
    environment.mk_dir_all("/project/sub").unwrap();
    environment.set_cwd("/project/sub");

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: None,
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    let cache_item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(cache_item.plugin_kind, PluginKind::Wasm);
    assert_eq!(cache_item.info.name, "test-plugin");
    let _ = environment.take_stderr_messages();
    Ok(())
  }

  #[tokio::test]
  async fn npm_node_modules_resolve_missing_package_errors() -> Result<()> {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "nope".to_string(),
          version: None,
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    let err = match plugin_cache.get_plugin_cache_item(&plugin_source).await {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let chained = dprint_core::plugins::error_to_string(&err);
    assert!(chained.contains("Resolving npm:nope"), "expected npm-spec context, got: {chained}");
    assert!(chained.contains("Could not find nope in node_modules"), "got: {chained}");
    Ok(())
  }

  #[tokio::test]
  async fn npm_node_modules_resolve_missing_plugin_file_errors() -> Result<()> {
    let environment = TestEnvironment::new();
    // package exists but the requested plugin file does not
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file(&PathBuf::from("/node_modules/foo/package.json"), "{}").unwrap();

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: None,
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    let err = match plugin_cache.get_plugin_cache_item(&plugin_source).await {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let chained = dprint_core::plugins::error_to_string(&err);
    assert!(chained.contains("Could not find plugin.wasm"), "got: {chained}");
    Ok(())
  }

  #[tokio::test]
  async fn npm_node_modules_resolve_suggests_the_plugin_file_the_package_ships() -> Result<()> {
    let environment = TestEnvironment::new();
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let resolve_error = |path: &str| {
      let plugin_cache = &plugin_cache;
      let path = path.to_string();
      async move {
        let plugin_source = PluginSourceReference {
          path_source: PathSource::new_npm(
            NpmSpecifier {
              name: "foo".to_string(),
              version: None,
              path,
            },
            None,
          ),
          checksum: None,
        };
        match plugin_cache.get_plugin_cache_item(&plugin_source).await {
          Ok(_) => panic!("expected an error"),
          Err(err) => dprint_core::plugins::error_to_string(&err),
        }
      }
    };

    // the suggestion is written the way the user would write it, which leaves
    // out the default plugin.wasm
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.wasm", "wasm").unwrap();
    let chained = resolve_error("plugin.json").await;
    assert!(
      chained.contains("The package contains plugin.wasm instead — reference it as `npm:foo`."),
      "got: {chained}"
    );

    environment.remove_file("/node_modules/foo/plugin.wasm").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", "{}").unwrap();
    let chained = resolve_error("plugin.wasm").await;
    assert!(
      chained.contains("The package contains plugin.json instead — reference it as `npm:foo/plugin.json`."),
      "got: {chained}"
    );
    Ok(())
  }

  #[tokio::test]
  async fn npm_registry_tarball_rejects_path_traversal_entries() -> Result<()> {
    use crate::test_helpers::create_test_npm_tarball_raw_paths;

    let environment = TestEnvironment::new();

    let packument = serde_json::json!({
      "versions": {
        "1.0.0": {
          "dist": { "tarball": "https://registry.npmjs.org/evil/-/evil-1.0.0.tgz" }
        }
      }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/evil", packument.to_string().into_bytes());
    let tarball = create_test_npm_tarball_raw_paths(&[("package/plugin.wasm", b"good"), ("package/../../../etc/passwd", b"pwned")]);
    environment.add_remote_file_bytes("https://registry.npmjs.org/evil/-/evil-1.0.0.tgz", tarball);

    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "evil".to_string(),
          version: Some("1.0.0".to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };

    let err = match plugin_cache.get_plugin_cache_item(&plugin_source).await {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    assert!(err.to_string().contains("outside output directory"), "got: {}", err);
    assert!(!environment.path_exists("/etc/passwd"));
    Ok(())
  }

  #[tokio::test]
  async fn should_resolve_redirected_process_plugin_with_relative_urls() -> Result<()> {
    let environment = TestEnvironment::new();

    let zip_bytes = &*crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    let zip_checksum = crate::test_helpers::PROCESS_PLUGIN_ZIP_CHECKSUM.as_str();
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64": {{ "reference": "./test-process-plugin.zip", "checksum": "{zip_checksum}" }},
  "linux-aarch64": {{ "reference": "./test-process-plugin.zip", "checksum": "{zip_checksum}" }},
  "darwin-x86_64": {{ "reference": "./test-process-plugin.zip", "checksum": "{zip_checksum}" }},
  "darwin-aarch64": {{ "reference": "./test-process-plugin.zip", "checksum": "{zip_checksum}" }},
  "windows-x86_64": {{ "reference": "./test-process-plugin.zip", "checksum": "{zip_checksum}" }},
  "windows-aarch64": {{ "reference": "./test-process-plugin.zip", "checksum": "{zip_checksum}" }}
}}"#,
    );

    let cdn_plugin_url = "https://cdn.example.com/plugins/v1/test-process.json";
    environment.add_remote_file_bytes(cdn_plugin_url, plugin_json.as_bytes().to_vec());
    environment.add_remote_file_bytes("https://cdn.example.com/plugins/v1/test-process-plugin.zip", zip_bytes.to_vec());
    let original_url = "https://plugins.example.com/test-process.json";
    environment.add_remote_file_redirect(original_url, cdn_plugin_url);

    let plugin_json_checksum = crate::utils::get_sha256_checksum(plugin_json.as_bytes());
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_remote(url::Url::parse(original_url).unwrap()),
      checksum: Some(plugin_json_checksum),
    };
    let cache_item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(cache_item.info.name, "test-process-plugin");
    assert_eq!(cache_item.info.version, "0.1.0");

    Ok(())
  }

  #[tokio::test]
  async fn process_plugin_manifest_falls_back_to_wasm_plugin() -> Result<()> {
    let wasm_checksum = get_sha256_checksum(WASM_PLUGIN_BYTES);
    let plugin_json = serde_json::json!({
      "schemaVersion": 2,
      "name": "test-process-plugin",
      "version": "0.1.0",
      "windows-x86_64": {
        "reference": "./test-process-plugin.zip",
        "checksum": &*crate::test_helpers::PROCESS_PLUGIN_ZIP_CHECKSUM,
      },
      "any": { "reference": "./plugin.wasm", "checksum": wasm_checksum },
    })
    .to_string();
    let plugin_json_url = "https://plugins.example.com/plugin.json";
    let wasm_url = "https://plugins.example.com/plugin.wasm";
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_remote_from_str(plugin_json_url),
      checksum: Some(get_sha256_checksum(plugin_json.as_bytes())),
    };

    let environment = TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch("riscv64");
    environment.add_remote_file_bytes(plugin_json_url, plugin_json.as_bytes().to_vec());
    environment.add_remote_file_bytes(wasm_url, WASM_PLUGIN_BYTES.to_vec());
    let plugin_cache = PluginCache::new(Downloader::for_testing(&environment));
    let cache_item = plugin_cache.get_plugin_cache_item(&plugin_source).await?;
    assert_eq!(cache_item.plugin_kind, PluginKind::Wasm);
    assert_eq!(cache_item.info.name, "test-plugin");
    assert_eq!(cache_item.process_command, None);
    let _ = environment.take_stderr_messages();

    // the kind that was set up is what's cached
    environment.add_remote_file_error(plugin_json_url, "must not be fetched again");
    environment.add_remote_file_error(wasm_url, "must not be fetched again");
    let cached = PluginCache::new(Downloader::for_testing(&environment))
      .get_plugin_cache_item(&plugin_source)
      .await?;
    assert_eq!(cached.plugin_kind, PluginKind::Wasm);
    assert_eq!(cached.file_path, cache_item.file_path);

    // the platform with an executable uses it
    let environment = TestEnvironment::new();
    environment.set_os("windows");
    environment.set_cpu_arch("x86_64");
    environment.add_remote_file_bytes(plugin_json_url, plugin_json.as_bytes().to_vec());
    environment.add_remote_file_bytes(
      "https://plugins.example.com/test-process-plugin.zip",
      crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES.clone(),
    );
    let cache_item = PluginCache::new(Downloader::for_testing(&environment))
      .get_plugin_cache_item(&plugin_source)
      .await;
    let _ = environment.take_stderr_messages();
    let cache_item = cache_item?;
    assert_eq!(cache_item.plugin_kind, PluginKind::Process);
    assert_eq!(cache_item.info.name, "test-process-plugin");
    Ok(())
  }

  #[tokio::test]
  async fn process_plugin_manifest_wasm_plugin_requires_checksum_and_no_command() {
    for (any, expected) in [
      (
        serde_json::json!({ "reference": "./plugin.wasm" }),
        "Expected a checksum in the process plugin's manifest file https://plugins.example.com/plugin.json for the current platform",
      ),
      (
        serde_json::json!({ "reference": "./plugin.wasm", "checksum": get_sha256_checksum(WASM_PLUGIN_BYTES), "command": ["./plugin.wasm"] }),
        "The process plugin's manifest file has a command for './plugin.wasm', which is a Wasm plugin. Remove the command.",
      ),
    ] {
      let plugin_json = serde_json::json!({ "schemaVersion": 2, "name": "test-plugin", "version": "0.2.0", "any": any }).to_string();
      let plugin_json_url = "https://plugins.example.com/plugin.json";
      let environment = TestEnvironment::new();
      environment.add_remote_file_bytes(plugin_json_url, plugin_json.as_bytes().to_vec());
      environment.add_remote_file_bytes("https://plugins.example.com/plugin.wasm", WASM_PLUGIN_BYTES.to_vec());
      let plugin_source = PluginSourceReference {
        path_source: PathSource::new_remote_from_str(plugin_json_url),
        checksum: Some(get_sha256_checksum(plugin_json.as_bytes())),
      };
      let err = PluginCache::new(Downloader::for_testing(&environment))
        .get_plugin_cache_item(&plugin_source)
        .await
        .err()
        .unwrap();
      let err = dprint_core::plugins::error_to_string(&err);
      assert!(err.contains(expected), "{err}");
    }
  }

  #[tokio::test]
  async fn local_process_plugin_manifest_with_unpinned_wasm_plugin() -> Result<()> {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/plugin").unwrap();
    environment.write_file_bytes("/plugin/plugin.wasm", WASM_PLUGIN_BYTES).unwrap();
    let plugin_json = serde_json::json!({ "schemaVersion": 2, "name": "test-plugin", "version": "0.2.0", "any": { "reference": "./plugin.wasm" } });
    environment.write_file("/plugin/plugin.json", &plugin_json.to_string()).unwrap();
    let plugin_source = PluginSourceReference {
      path_source: PathSource::new_local(environment.canonicalize("/plugin/plugin.json").unwrap()),
      checksum: None,
    };
    let cache_item = PluginCache::new(Downloader::for_testing(&environment))
      .get_plugin_cache_item(&plugin_source)
      .await?;
    assert_eq!(cache_item.plugin_kind, PluginKind::Wasm);
    assert!(cache_item.was_set_up);
    let _ = environment.take_stderr_messages();

    // changing the Wasm file sets it up again
    environment.write_file_bytes("/plugin/plugin.wasm", WASM_PLUGIN_0_1_0_BYTES).unwrap();
    let cache_item = PluginCache::new(Downloader::for_testing(&environment))
      .get_plugin_cache_item(&plugin_source)
      .await?;
    assert_eq!(cache_item.plugin_kind, PluginKind::Wasm);
    assert_eq!(cache_item.info.version, "0.1.0");
    let _ = environment.take_stderr_messages();
    Ok(())
  }
}
