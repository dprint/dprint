use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::SystemTime;

use boxed_error::Boxed;
use flate2::read::GzDecoder;
use tar::Archive;

use deno_npmrc::RegistryConfig;
use deno_semver::Version;

use crate::environment::DownloadOptions;
use crate::environment::DownloadProxy;
use crate::environment::Environment;
use crate::plugins::AutoInstallError;
use crate::plugins::AutoInstallPlugins;
use crate::plugins::implementations::GetOsPathError;
use crate::plugins::implementations::ParseProcessPluginFileError;
use crate::plugins::not_installed_error;
use crate::utils::AllowedHosts;
use crate::utils::DependencyAgeCutoff;
use crate::utils::DownloadError;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use crate::utils::MinimumDependencyAge;
use crate::utils::MinimumDependencyAgeArg;
use crate::utils::NoProxy;
use crate::utils::NpmSpecifier;
use crate::utils::NpmrcProxy;
use crate::utils::ParseNpmSpecifierError;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::UntrustedDownloadError;
use crate::utils::get_sha256_checksum;
use crate::utils::parse_rfc3339;
use crate::utils::replace_control_chars;

#[derive(Debug, thiserror::Error)]
#[error(
  "Resolving npm dependency for process plugin '{plugin_name}': Invalid checksum for npm package {name}@{version}. \
  The tarball's contents don't match the expected SHA-256.\n\n\
  The checksum did not match the expected checksum.\n\nActual: {actual}\nExpected: {expected}"
)]
pub struct InvalidDependencyChecksumError {
  pub plugin_name: String,
  pub name: String,
  pub version: String,
  pub actual: String,
  pub expected: String,
}

#[derive(Debug, Boxed)]
pub struct NpmResolutionError(pub Box<NpmResolutionErrorKind>);

#[derive(Debug, thiserror::Error)]
pub enum NpmResolutionErrorKind {
  #[error(transparent)]
  MinimumDependencyAge(#[from] MinimumDependencyAgeError),
  #[error(transparent)]
  UntrustedDownload(#[from] UntrustedDownloadError),
  #[error(transparent)]
  AutoInstall(#[from] AutoInstallError),
  #[error(transparent)]
  ParseNpmSpecifier(#[from] ParseNpmSpecifierError),
  #[error(transparent)]
  GetOsPath(#[from] GetOsPathError),
  #[error("Failed to parse npm packument URL: {url}")]
  ParsePackumentUrl {
    url: String,
    #[source]
    err: url::ParseError,
  },
  #[error("Failed to parse npm tarball URL: {url}")]
  ParseTarballUrl {
    url: String,
    #[source]
    err: url::ParseError,
  },
  #[error("Failed to fetch npm packument for {name}")]
  FetchPackument {
    name: String,
    #[source]
    err: DownloadError,
  },
  #[error("Failed to parse npm packument for {name}")]
  ParsePackument {
    name: String,
    #[source]
    err: serde_json::Error,
  },
  #[error("Failed to download npm tarball for {name}@{version}")]
  DownloadTarball {
    name: String,
    version: String,
    #[source]
    err: DownloadError,
  },
  #[error("Missing dist-tags.latest for {name}")]
  MissingLatestTag { name: String },
  #[error("Invalid packument for {name}: missing 'versions' object")]
  MissingVersionsObject { name: String },
  #[error("Version {version} not found for package {name}")]
  VersionNotFound { version: String, name: String },
  #[error("Missing tarball URL for {name}@{version}")]
  MissingTarballUrl { name: String, version: String },
  #[error("Cannot resolve npm plugin without a version from the registry")]
  MissingVersionForRegistry,
  #[error(
    "Invalid checksum for npm package {specifier}. Check the plugin's release notes for the expected checksum.\n\nActual: {actual}\nExpected: {expected}"
  )]
  InvalidChecksum { specifier: String, actual: String, expected: String },
  #[error(
    "The npm plugin must have a checksum specified for security reasons \
    since it is not a Wasm plugin. Check the plugin's release notes for what \
    the checksum is or if you trust the source, you may specify: {specifier}@{actual}"
  )]
  MissingChecksum { specifier: String, actual: String },
  #[error("Could not find a plugin.wasm or plugin.json in npm package {name}")]
  MissingPluginFileInPackage { name: String },
  #[error("{0}")]
  MissingPluginFile(String),
  #[error("Failed to read {}", path.display())]
  ReadFile {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
  #[error("Failed to remove {}", path.display())]
  RemoveDir {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
  #[error("Failed to read the checksum of {}", path.display())]
  ReadDirChecksum { path: PathBuf },
  #[error("{0}")]
  NodeModulesMissing(String),
  #[error("Internal error: expected the plugin file to have a parent directory")]
  MissingParentDir,
  #[error("Resolving npm dependency for process plugin '{plugin_name}'")]
  ProcessPluginDependency {
    plugin_name: String,
    #[source]
    err: NpmResolutionError,
  },
  #[error("npm reference in plugin '{plugin_name}' must include a version: {specifier}")]
  MissingNpmReferenceVersion { plugin_name: String, specifier: String },
  #[error("npm reference in plugin '{plugin_name}' must have a checksum: {specifier}")]
  MissingNpmReferenceChecksum { plugin_name: String, specifier: String },
  #[error("npm reference in plugin '{plugin_name}' can't have a command, which is only for a zip file: {specifier}")]
  NpmReferenceWithCommand { plugin_name: String, specifier: String },
  #[error(transparent)]
  InvalidDependencyChecksum(Box<InvalidDependencyChecksumError>),
  #[error("npm package {name}@{version} for {plugin_name} did not contain the executable at the path given by the plugin.json reference ({path}).")]
  MissingDependencyExecutable {
    name: String,
    version: String,
    plugin_name: String,
    path: String,
  },
  #[error(
    "Could not find {name} in node_modules, which has the executable of process plugin '{plugin_name}' for this platform. \
    Make sure the optional dependencies of the plugin's package are installed. Failed getting it from the npm registry"
  )]
  MissingNodeModulesDependency {
    name: String,
    plugin_name: String,
    #[source]
    err: NpmResolutionError,
  },
  #[error("{} for {plugin_name} did not contain the executable at the path given by the plugin.json reference ({path}).", package_dir.display())]
  MissingNodeModulesDependencyExecutable { package_dir: PathBuf, plugin_name: String, path: String },
  #[error("Failed to parse process plugin manifest (plugin.json)")]
  ParsePluginManifest {
    #[source]
    err: ParseProcessPluginFileError,
  },
  #[error(
    "Process plugin '{plugin_name}' was installed via npm but its plugin.json references the platform \
    binary over the network ({reference}). Network references aren't allowed for npm-installed plugins; \
    the plugin author needs to ship the binary inside the npm package or as a separate npm package."
  )]
  DisallowedNetworkReference { plugin_name: String, reference: String },
  #[error(
    "Process plugin '{plugin_name}' was installed via npm but its plugin.json references the platform \
    binary by a path outside the package ({reference}). npm-installed plugins may only reference a binary \
    shipped inside the package (a relative path) or another npm package (an npm: specifier); \
    the plugin author needs to fix the reference."
  )]
  DisallowedExternalReference { plugin_name: String, reference: String },
  #[error("Failed to read npm tarball entries")]
  ReadTarballEntries(#[source] std::io::Error),
  #[error("Failed to read npm tarball entry")]
  ReadTarballEntry(#[source] std::io::Error),
  #[error("Failed to get entry path")]
  ReadTarballEntryPath(#[source] std::io::Error),
  #[error("Refusing to extract npm tarball entry with non-relative top-level component: {}", .0.display())]
  NonRelativeTarballEntry(PathBuf),
  #[error("Inconsistent npm tarball: expected all entries under '{expected}/' but found '{}'", found.display())]
  InconsistentTarballWrapper { expected: String, found: PathBuf },
  #[error("Refusing to extract tarball entry outside output directory: {}", .0.display())]
  TarballEntryOutsideDir(PathBuf),
  #[error("npm tarball contained no extractable files (expected at least one file under a wrapper directory)")]
  EmptyTarball,
  #[cfg(unix)]
  #[error("Failed to set permissions on {}", path.display())]
  SetPermissions {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error(transparent)]
  Join(#[from] tokio::task::JoinError),
}

impl NpmResolutionError {
  pub fn as_minimum_dependency_age(&self) -> Option<&MinimumDependencyAgeError> {
    match self.as_kind() {
      NpmResolutionErrorKind::MinimumDependencyAge(err) => Some(err),
      NpmResolutionErrorKind::ProcessPluginDependency { err, .. } | NpmResolutionErrorKind::MissingNodeModulesDependency { err, .. } => {
        err.as_minimum_dependency_age()
      }
      NpmResolutionErrorKind::UntrustedDownload(_)
      | NpmResolutionErrorKind::AutoInstall(_)
      | NpmResolutionErrorKind::ParseNpmSpecifier(_)
      | NpmResolutionErrorKind::GetOsPath(_)
      | NpmResolutionErrorKind::ParsePackumentUrl { .. }
      | NpmResolutionErrorKind::ParseTarballUrl { .. }
      | NpmResolutionErrorKind::FetchPackument { .. }
      | NpmResolutionErrorKind::ParsePackument { .. }
      | NpmResolutionErrorKind::DownloadTarball { .. }
      | NpmResolutionErrorKind::MissingLatestTag { .. }
      | NpmResolutionErrorKind::MissingVersionsObject { .. }
      | NpmResolutionErrorKind::VersionNotFound { .. }
      | NpmResolutionErrorKind::MissingTarballUrl { .. }
      | NpmResolutionErrorKind::MissingVersionForRegistry
      | NpmResolutionErrorKind::InvalidChecksum { .. }
      | NpmResolutionErrorKind::MissingChecksum { .. }
      | NpmResolutionErrorKind::MissingPluginFileInPackage { .. }
      | NpmResolutionErrorKind::MissingPluginFile(_)
      | NpmResolutionErrorKind::ReadFile { .. }
      | NpmResolutionErrorKind::RemoveDir { .. }
      | NpmResolutionErrorKind::ReadDirChecksum { .. }
      | NpmResolutionErrorKind::NodeModulesMissing(_)
      | NpmResolutionErrorKind::MissingParentDir
      | NpmResolutionErrorKind::MissingNpmReferenceVersion { .. }
      | NpmResolutionErrorKind::MissingNpmReferenceChecksum { .. }
      | NpmResolutionErrorKind::NpmReferenceWithCommand { .. }
      | NpmResolutionErrorKind::InvalidDependencyChecksum(_)
      | NpmResolutionErrorKind::MissingDependencyExecutable { .. }
      | NpmResolutionErrorKind::MissingNodeModulesDependencyExecutable { .. }
      | NpmResolutionErrorKind::ParsePluginManifest { .. }
      | NpmResolutionErrorKind::DisallowedNetworkReference { .. }
      | NpmResolutionErrorKind::DisallowedExternalReference { .. }
      | NpmResolutionErrorKind::ReadTarballEntries(_)
      | NpmResolutionErrorKind::ReadTarballEntry(_)
      | NpmResolutionErrorKind::ReadTarballEntryPath(_)
      | NpmResolutionErrorKind::NonRelativeTarballEntry(_)
      | NpmResolutionErrorKind::InconsistentTarballWrapper { .. }
      | NpmResolutionErrorKind::TarballEntryOutsideDir(_)
      | NpmResolutionErrorKind::EmptyTarball
      | NpmResolutionErrorKind::Io(_)
      | NpmResolutionErrorKind::Join(_) => None,
      #[cfg(unix)]
      NpmResolutionErrorKind::SetPermissions { .. } => None,
    }
  }

  pub fn is_minimum_dependency_age(&self) -> bool {
    self.as_minimum_dependency_age().is_some()
  }

  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self.as_kind() {
      NpmResolutionErrorKind::UntrustedDownload(err) => Some(err),
      NpmResolutionErrorKind::FetchPackument { err, .. } | NpmResolutionErrorKind::DownloadTarball { err, .. } => err.as_untrusted_download(),
      NpmResolutionErrorKind::ProcessPluginDependency { err, .. } | NpmResolutionErrorKind::MissingNodeModulesDependency { err, .. } => {
        err.as_untrusted_download()
      }
      NpmResolutionErrorKind::MinimumDependencyAge(_)
      | NpmResolutionErrorKind::AutoInstall(_)
      | NpmResolutionErrorKind::ParseNpmSpecifier(_)
      | NpmResolutionErrorKind::GetOsPath(_)
      | NpmResolutionErrorKind::ParsePackumentUrl { .. }
      | NpmResolutionErrorKind::ParseTarballUrl { .. }
      | NpmResolutionErrorKind::ParsePackument { .. }
      | NpmResolutionErrorKind::MissingLatestTag { .. }
      | NpmResolutionErrorKind::MissingVersionsObject { .. }
      | NpmResolutionErrorKind::VersionNotFound { .. }
      | NpmResolutionErrorKind::MissingTarballUrl { .. }
      | NpmResolutionErrorKind::MissingVersionForRegistry
      | NpmResolutionErrorKind::InvalidChecksum { .. }
      | NpmResolutionErrorKind::MissingChecksum { .. }
      | NpmResolutionErrorKind::MissingPluginFileInPackage { .. }
      | NpmResolutionErrorKind::MissingPluginFile(_)
      | NpmResolutionErrorKind::ReadFile { .. }
      | NpmResolutionErrorKind::RemoveDir { .. }
      | NpmResolutionErrorKind::ReadDirChecksum { .. }
      | NpmResolutionErrorKind::NodeModulesMissing(_)
      | NpmResolutionErrorKind::MissingParentDir
      | NpmResolutionErrorKind::MissingNpmReferenceVersion { .. }
      | NpmResolutionErrorKind::MissingNpmReferenceChecksum { .. }
      | NpmResolutionErrorKind::NpmReferenceWithCommand { .. }
      | NpmResolutionErrorKind::InvalidDependencyChecksum(_)
      | NpmResolutionErrorKind::MissingDependencyExecutable { .. }
      | NpmResolutionErrorKind::MissingNodeModulesDependencyExecutable { .. }
      | NpmResolutionErrorKind::ParsePluginManifest { .. }
      | NpmResolutionErrorKind::DisallowedNetworkReference { .. }
      | NpmResolutionErrorKind::DisallowedExternalReference { .. }
      | NpmResolutionErrorKind::ReadTarballEntries(_)
      | NpmResolutionErrorKind::ReadTarballEntry(_)
      | NpmResolutionErrorKind::ReadTarballEntryPath(_)
      | NpmResolutionErrorKind::NonRelativeTarballEntry(_)
      | NpmResolutionErrorKind::InconsistentTarballWrapper { .. }
      | NpmResolutionErrorKind::TarballEntryOutsideDir(_)
      | NpmResolutionErrorKind::EmptyTarball
      | NpmResolutionErrorKind::Io(_)
      | NpmResolutionErrorKind::Join(_) => None,
      #[cfg(unix)]
      NpmResolutionErrorKind::SetPermissions { .. } => None,
    }
  }
}

/// Resolved npm registry for a package, including the auth header to send
/// with requests (if the configured `.npmrc` provides one) and the proxy to
/// send them through (if npm is configured with one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpmRegistryResolution {
  pub url: String,
  pub auth_header: Option<String>,
  pub proxy: Option<NpmProxy>,
}

impl NpmRegistryResolution {
  pub fn packument_download_options(&self, packument_url: &url::Url) -> DownloadOptions<'_> {
    DownloadOptions {
      auth: self.auth_header.as_deref(),
      proxy: self.proxy_for(packument_url),
      cache_validators: Default::default(),
      fail_fast: false,
      https_only: false,
      max_size: None,
    }
  }

  /// Only sends the registry auth if the tarball is on the same origin as the
  /// registry (don't leak credentials to a CDN).
  pub fn tarball_download_options(&self, packument_url: &url::Url, tarball_url: &url::Url) -> DownloadOptions<'_> {
    DownloadOptions {
      auth: same_origin_auth(packument_url, tarball_url, self.auth_header.as_deref()),
      proxy: self.proxy_for(tarball_url),
      cache_validators: Default::default(),
      fail_fast: false,
      https_only: false,
      max_size: None,
    }
  }

  /// Gets the proxy of an `.npmrc` file that isn't the user's own that a
  /// request of the url is sent through, which the download policy needs to
  /// allow (see `NpmrcProxy`). It's `None` when the request errors anyway
  /// because the proxy isn't an allowed host.
  pub fn npmrc_proxy_for(&self, url: &url::Url, allowed_hosts: &AllowedHosts) -> Option<&NpmrcProxy> {
    match self.proxy_for(url) {
      DownloadProxy::Npmrc { source, url: proxy } => allowed_hosts.ensure_allows_proxy(url, proxy).is_ok().then_some(source),
      DownloadProxy::Environment | DownloadProxy::Url(_) | DownloadProxy::Direct => None,
    }
  }

  fn proxy_for(&self, url: &url::Url) -> DownloadProxy<'_> {
    let Some(proxy) = &self.proxy else {
      return DownloadProxy::Environment;
    };
    let is_excluded = match (&proxy.no_proxy, url.host_str()) {
      (Some(no_proxy), Some(host)) => NoProxy::from_string(no_proxy).contains(host),
      _ => false,
    };
    // npm connects directly to a host it's told not to proxy
    if is_excluded {
      DownloadProxy::Direct
    } else if let Some(source) = &proxy.npmrc {
      DownloadProxy::Npmrc { url: &proxy.url, source }
    } else {
      DownloadProxy::Url(&proxy.url)
    }
  }
}

/// The proxy npm is configured to send its requests through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpmProxy {
  pub url: String,
  /// Hosts to not use the proxy for (npm's `noproxy` setting).
  pub no_proxy: Option<String>,
  /// The setting of the `.npmrc` file it's from when that isn't the user's
  /// own (ex. the project's), which the download policy needs to allow
  /// sending downloads through (see `NpmrcProxy`).
  pub npmrc: Option<NpmrcProxy>,
}

/// The result of resolving an npm plugin specifier.
pub struct NpmResolvedPlugin {
  /// The extracted plugin bytes (wasm binary or plugin.json contents).
  pub plugin_bytes: Vec<u8>,
  /// Whether this is a wasm or process plugin.
  pub plugin_kind: PluginKind,
  /// The local path to the plugin file on disk.
  /// Used as the PathSource for setup so process plugin manifests
  /// can resolve relative URLs against the package directory.
  pub local_path: PathSource,
  /// For npm-resolved process plugins, the executable in the per-platform
  /// package that `setup_process_plugin` runs in place.
  pub pre_resolved_executable: Option<PreResolvedProcessPluginExecutable>,
  /// The plugin file path within the package — the same as `specifier.path`,
  /// except when the path was detected (pathless `dprint add`), in which case
  /// it's the detected `plugin.wasm` / `plugin.json`.
  pub resolved_path: String,
  /// SHA-256 of the package tarball. For `dprint add` this is the checksum to
  /// write into the config. `None` for node_modules resolution (no tarball).
  pub tarball_checksum: Option<String>,
}

/// The executable of a process plugin in a per-platform npm package, which is
/// run in place so it sits alongside anything else the package ships. It may
/// be a Wasm file instead (a `.wasm` path), which is set up as a Wasm plugin.
pub struct PreResolvedProcessPluginExecutable {
  pub name: String,
  pub version: String,
  pub executable_path: PathBuf,
  /// Where the per-platform package is.
  pub location: NpmExecutableLocation,
}

pub enum NpmExecutableLocation {
  /// Extracted in the npm cache from the tarball with this checksum, which was
  /// verified against the plugin.json's.
  NpmCache { tarball_checksum: String },
  /// Run where it is, which is trusted as-is (ex. installed in node_modules by
  /// a package manager or the path of an executable in a config file).
  InPlace,
}

/// Information about the latest published version of an npm-distributed plugin.
pub struct NpmLatestInfo {
  pub version: String,
  /// SHA-256 of the latest tarball. Populated when `want_tarball_sha` was set
  /// on the request, or whenever the plugin is non-wasm (where a checksum is
  /// always required in the dprint.json specifier).
  pub tarball_sha256: Option<String>,
}

/// Inputs to [`fetch_npm_latest_info`].
pub struct FetchNpmLatestInfo<'a> {
  pub specifier: &'a NpmSpecifier,
  /// Directory to start the `.npmrc` walk from when resolving the registry.
  /// `None` falls back to `~/.npmrc` and then the default registry.
  pub start_dir: Option<&'a Path>,
  /// Force computing the tarball checksum even for wasm plugins, for an entry
  /// that's written with one (ex. `dprint add --checksum`). Non-wasm plugins
  /// always compute the checksum regardless.
  pub want_tarball_sha: bool,
  /// When set, a version published after the cutoff is passed over for the
  /// newest one old enough. See [`select_version_from_packument`].
  pub minimum_dependency_age: Option<&'a DependencyAgeCutoff>,
}

/// Fetches the latest version of an npm-distributed plugin (and, when needed,
/// the SHA-256 of its tarball). Used by `dprint config update` and `dprint add`.
pub async fn fetch_npm_latest_info(args: FetchNpmLatestInfo<'_>, downloader: &Downloader<impl Environment>) -> Result<NpmLatestInfo, NpmResolutionError> {
  let environment = downloader.environment();
  let FetchNpmLatestInfo {
    specifier,
    start_dir,
    want_tarball_sha,
    minimum_dependency_age,
  } = args;
  let registry = resolve_registry_for_package(&specifier.name, start_dir, environment)?;
  let (packument, packument_url) = fetch_packument(&specifier.name, &registry, downloader).await?;
  let latest_version = select_version_from_packument(&packument, &specifier.name, minimum_dependency_age, environment)?;
  warn_if_deprecated(&packument, &specifier.name, &latest_version, environment);

  let need_tarball_sha = want_tarball_sha || specifier.plugin_kind() != PluginKind::Wasm;
  let tarball_sha256 = if need_tarball_sha {
    let tarball_url_str = get_tarball_url_from_packument(&packument, &latest_version, &specifier.name)?;
    let tarball_url = url::Url::parse(&tarball_url_str).map_err(|err| {
      NpmResolutionErrorKind::ParseTarballUrl {
        url: tarball_url_str.clone(),
        err,
      }
      .into_box()
    })?;
    let tarball_options = registry.tarball_download_options(&packument_url, &tarball_url);
    let (_, tarball_file) = downloader.download_file_err_404(&tarball_url, tarball_options).await.map_err(|err| {
      NpmResolutionErrorKind::DownloadTarball {
        name: specifier.name.clone(),
        version: latest_version.clone(),
        err,
      }
      .into_box()
    })?;
    Some(get_sha256_checksum(&tarball_file.content))
  } else {
    None
  };

  Ok(NpmLatestInfo {
    version: latest_version,
    tarball_sha256,
  })
}

/// Resolves the latest published version of a package from its packument.
/// Used by `dprint add` to pin an unversioned specifier before setup.
pub async fn resolve_npm_latest_version(
  name: &str,
  start_dir: Option<&Path>,
  minimum_dependency_age: Option<&DependencyAgeCutoff>,
  downloader: &Downloader<impl Environment>,
) -> Result<String, NpmResolutionError> {
  let environment = downloader.environment();
  let registry = resolve_registry_for_package(name, start_dir, environment)?;
  let (packument, _) = fetch_packument(name, &registry, downloader).await?;
  let version = select_version_from_packument(&packument, name, minimum_dependency_age, environment)?;
  warn_if_deprecated(&packument, name, &version, environment);
  Ok(version)
}

/// Reads the cached tarball checksum for `name@version`, if a prior setup
/// recorded one. The checksum is a package-version property (the same for any
/// plugin file the package ships), so `dprint add` can reuse it without
/// re-downloading the tarball.
pub fn read_npm_tarball_checksum(name: &str, version: &str, start_dir: Option<&Path>, environment: &impl Environment) -> Option<String> {
  let registry = resolve_registry_for_package(name, start_dir, environment).ok()?;
  let registry_segment = registry_dir_segment(&registry.url);
  let extract_dir = get_npm_extract_dir(&registry_segment, name, version, environment);
  read_npm_package_dir_checksum(&extract_dir, environment)
}

/// For a pathless `dprint add` on a repeat add: if `name@version` is already
/// extracted in the cache, detect which plugin file it ships (preferring
/// `plugin.wasm` over `plugin.json`) without re-downloading. Returns the path
/// and its kind, or `None` if the package isn't extracted or ships neither
/// conventional file (so the caller falls back to a full download).
pub fn detect_extracted_npm_plugin(name: &str, version: &str, start_dir: Option<&Path>, environment: &impl Environment) -> Option<(String, PluginKind)> {
  let registry = resolve_registry_for_package(name, start_dir, environment).ok()?;
  let registry_segment = registry_dir_segment(&registry.url);
  let extract_dir = get_npm_extract_dir(&registry_segment, name, version, environment);
  if !environment.path_exists(&extract_dir) {
    return None;
  }
  let path = detect_plugin_path_in_dir(&extract_dir, environment)?;
  let kind = plugin_kind_from_path(&path);
  Some((path, kind))
}

/// Inspects whether an npm package installed in `node_modules` (walking up from
/// `start_dir`) is a wasm or process plugin, based on which plugin file sits at
/// its root. Returns `None` if the package isn't installed or contains neither
/// file. Lets `dprint add` write `/plugin.json` for an unversioned process
/// plugin without hitting the registry.
pub fn detect_npm_plugin_kind_in_node_modules(package_name: &str, start_dir: &Path, environment: &impl Environment) -> Option<PluginKind> {
  let package_dir = find_package_in_node_modules(package_name, start_dir, environment).ok().flatten()?;
  if environment.path_exists(package_dir.join("plugin.wasm")) {
    Some(PluginKind::Wasm)
  } else if environment.path_exists(package_dir.join("plugin.json")) {
    Some(PluginKind::Process)
  } else {
    None
  }
}

/// Resolves the minimum dependency age in effect, checking (in order):
/// 1. the `--minimum-dependency-age` flag
/// 2. `min-release-age` in the nearest .npmrc walking up from `start_dir`
/// 3. `min-release-age` in ~/.npmrc
///
/// `None` means no age requirement, which is dprint's default — a version is
/// only held back when the user asks for it.
pub fn resolve_dependency_age_cutoff(
  flag: Option<&MinimumDependencyAgeArg>,
  start_dir: Option<&Path>,
  environment: &impl Environment,
) -> Option<DependencyAgeCutoff> {
  let now = environment.sys_time_now();
  // an explicit flag decides it, including `--minimum-dependency-age=0`
  // turning off an age an .npmrc would otherwise set
  if let Some(flag) = flag {
    return DependencyAgeCutoff::new(flag.age(), format!("--minimum-dependency-age {}", flag.text()), now);
  }
  let days = NpmrcChain::load(start_dir, environment).min_release_age_days()?;
  DependencyAgeCutoff::new(&MinimumDependencyAge::from_days(days), format!("min-release-age={} in .npmrc", days), now)
}

/// No published version of a package is old enough to satisfy the configured
/// minimum dependency age. Distinguished from other resolution failures so
/// `dprint config update` can leave the plugin where it is instead of
/// reporting an error.
#[derive(Debug, thiserror::Error)]
pub enum MinimumDependencyAgeError {
  #[error("No version of {name} at or below {latest} is old enough for the minimum dependency age ({configured}).")]
  TooNew { name: String, latest: String, configured: String },
  /// The newest versions are too new and the latest tag isn't a version,
  /// so there's nothing to bound walking back through the older ones.
  #[error(
    "The latest version of {name} is too new for the minimum dependency age ({configured}) and isn't a valid version ('{latest}'), so an older one can't be chosen"
  )]
  InvalidLatestVersion {
    name: String,
    latest: String,
    configured: String,
    #[source]
    err: deno_semver::npm::NpmVersionParseError,
  },
}

/// Fetches and parses a package's packument, returning it alongside the URL it
/// was fetched from (needed for the same-origin check when downloading the
/// tarball).
async fn fetch_packument(
  name: &str,
  registry: &NpmRegistryResolution,
  downloader: &Downloader<impl Environment>,
) -> Result<(serde_json::Value, url::Url), NpmResolutionError> {
  let packument_url_str = get_packument_url(&registry.url, name);
  let packument_url = url::Url::parse(&packument_url_str).map_err(|err| {
    NpmResolutionErrorKind::ParsePackumentUrl {
      url: packument_url_str.clone(),
      err,
    }
    .into_box()
  })?;
  let packument = fetch_packument_with_options(name, &packument_url, registry.packument_download_options(&packument_url), downloader).await?;
  Ok((packument, packument_url))
}

pub async fn fetch_packument_with_options(
  name: &str,
  packument_url: &url::Url,
  options: DownloadOptions<'_>,
  downloader: &Downloader<impl Environment>,
) -> Result<serde_json::Value, NpmResolutionError> {
  let (_, packument_file) = downloader
    .download_file_err_404(packument_url, options)
    .await
    .map_err(|err| NpmResolutionErrorKind::FetchPackument { name: name.to_string(), err }.into_box())?;
  serde_json::from_slice(&packument_file.content).map_err(|err| NpmResolutionErrorKind::ParsePackument { name: name.to_string(), err }.into_box())
}

/// Picks the version of a package to resolve to, which is `dist-tags.latest`
/// unless a minimum dependency age is configured and that version is younger
/// than it. In that case the newest version published before the cutoff is
/// used instead — the newest release is the one a supply chain attack lands
/// in, so holding off on it for a few days is what the option buys.
///
/// Only versions at or below `dist-tags.latest` are considered, and
/// prereleases are passed over unless the latest tag is itself one — so a
/// package publishing a `next` prerelease can't have it selected by a walk
/// back the user didn't ask for, while a package with nothing but prereleases
/// still resolves. Deprecated versions are passed over too unless nothing
/// else is old enough, which is what npm does when resolving a range.
///
/// A version the registry reports no publish date for can't be shown to be
/// too new, so it stays eligible and the caller is warned. Failing against a
/// registry that doesn't serve `time` would be worse than saying so.
fn select_version_from_packument(
  packument: &serde_json::Value,
  name: &str,
  cutoff: Option<&DependencyAgeCutoff>,
  environment: &impl Environment,
) -> Result<String, NpmResolutionError> {
  let version = find_version_in_packument(packument, name, cutoff, environment)?;
  let latest = latest_version_from_packument(packument, name)?;
  if let Some(cutoff) = cutoff
    && version != latest
  {
    log_stderr_info!(
      environment,
      "Using {} {} instead of {}, which is newer than the minimum dependency age allows ({}). Pass --minimum-dependency-age=0 to use the latest version.",
      name,
      version,
      latest,
      cutoff.description(),
    );
  }
  Ok(version)
}

/// Finds the version for `select_version_from_packument`, leaving it to the
/// caller to say when it's not the latest one.
pub fn find_version_in_packument(
  packument: &serde_json::Value,
  name: &str,
  cutoff: Option<&DependencyAgeCutoff>,
  environment: &impl Environment,
) -> Result<String, NpmResolutionError> {
  let latest = latest_version_from_packument(packument, name)?;
  let Some(cutoff) = cutoff else {
    return Ok(latest);
  };
  let times = packument.get("time").and_then(|time| time.as_object());
  let Some(times) = times else {
    log_warn!(
      environment,
      "Could not check the age of {} — its registry doesn't report publish times. Using {}.",
      name,
      latest
    );
    return Ok(latest);
  };
  match published_time(times, &latest) {
    Some(published) if !cutoff.is_too_new(published) => return Ok(latest),
    None => {
      log_warn!(
        environment,
        "Could not check the age of {}@{} — its registry doesn't report when it was published. Using it anyway.",
        name,
        latest
      );
      return Ok(latest);
    }
    Some(_) => {} // too new — fall through and walk back
  }

  // a latest tag that isn't a version leaves nothing to measure the rest of
  // the package against, so the walk back is refused rather than run without
  // its ceiling — which would let it reach past the release the tag names
  let latest_version = match Version::parse_from_npm(&latest) {
    Ok(version) => version,
    Err(err) => {
      return Err(
        MinimumDependencyAgeError::InvalidLatestVersion {
          name: name.to_string(),
          latest,
          configured: cutoff.description().to_string(),
          err,
        }
        .into(),
      );
    }
  };
  // a package whose latest tag is itself a prerelease has nothing but
  // prereleases to walk back through, so they're only passed over when there's
  // a stable line to walk back along
  let allow_prerelease = !latest_version.pre.is_empty();
  // ranked by whether the version isn't deprecated first, then by the version
  let mut best: Option<((bool, Version), &str)> = None;
  let mut best_is_undated = false;
  for version_text in packument.get("versions").and_then(|v| v.as_object()).into_iter().flatten().map(|(key, _)| key) {
    let Ok(version) = Version::parse_from_npm(version_text) else {
      continue;
    };
    if !allow_prerelease && !version.pre.is_empty() {
      continue;
    }
    if version > latest_version {
      continue;
    }
    // a version the registry reports no date for can't be shown to be too new,
    // so it stays in the running (matching what happens when the latest version
    // has no date) and the caller is warned about the one that gets picked
    let published = published_time(times, version_text);
    if published.is_some_and(|published| cutoff.is_too_new(published)) {
      continue;
    }
    let rank = (deprecation_message(packument, version_text).is_none(), version);
    if best.as_ref().is_none_or(|(best, _)| rank > *best) {
      best_is_undated = published.is_none();
      best = Some((rank, version_text));
    }
  }

  match best {
    Some((_, version)) => {
      if best_is_undated {
        log_warn!(
          environment,
          "Could not check the age of {}@{} — its registry doesn't report when it was published. Using it anyway.",
          name,
          version
        );
      }
      Ok(version.to_string())
    }
    None => Err(too_new_error(name, &latest, cutoff)),
  }
}

/// The error for a package with nothing left to select once the minimum
/// dependency age has ruled its newest releases out.
fn too_new_error(name: &str, latest: &str, cutoff: &DependencyAgeCutoff) -> NpmResolutionError {
  MinimumDependencyAgeError::TooNew {
    name: name.to_string(),
    latest: latest.to_string(),
    configured: cutoff.description().to_string(),
  }
  .into()
}

/// When a packument says a version was published, or `None` when it reports no
/// date for it (or one this dprint can't read).
fn published_time(times: &serde_json::Map<String, serde_json::Value>, version: &str) -> Option<SystemTime> {
  parse_rfc3339(times.get(version)?.as_str()?)
}

/// Reads `dist-tags.latest` from a packument.
pub fn latest_version_from_packument(packument: &serde_json::Value, name: &str) -> Result<String, NpmResolutionError> {
  packument
    .get("dist-tags")
    .and_then(|d| d.get("latest"))
    .and_then(|v| v.as_str())
    .map(|s| s.to_string())
    .ok_or_else(|| NpmResolutionErrorKind::MissingLatestTag { name: name.to_string() }.into_box())
}

thread_local! {
  static WARNED_DEPRECATED_NPM_PACKAGES: RefCell<HashSet<String>> = Default::default();
}

/// Warns when a packument says a version was deprecated, using the message its
/// publisher left (ex. that the package was renamed). Warns once per version
/// since resolving a version and then downloading it both read the packument.
fn warn_if_deprecated(packument: &serde_json::Value, name: &str, version: &str, environment: &impl Environment) {
  let Some(message) = deprecation_message(packument, version) else {
    return;
  };
  let package = format!("{}@{}", name, version);
  if WARNED_DEPRECATED_NPM_PACKAGES.with_borrow_mut(|warned| warned.insert(package.clone())) {
    // the message is whatever the publisher wrote, so don't let it send escape
    // sequences to the terminal
    log_warn!(environment, "npm package {} is deprecated: {}", package, replace_control_chars(message));
  }
}

/// The message a version was deprecated with, or `None` if it isn't deprecated.
/// An empty message is how npm un-deprecates a version.
fn deprecation_message<'a>(packument: &'a serde_json::Value, version: &str) -> Option<&'a str> {
  packument
    .get("versions")?
    .get(version)?
    .get("deprecated")?
    .as_str()
    .filter(|message| !message.is_empty())
}

/// Picks the plugin file a package ships at its root, preferring `plugin.wasm`
/// over `plugin.json` if (unusually) both are present. Returns `None` if
/// neither exists. Run against the extracted package directory for a pathless
/// `dprint add`.
fn detect_plugin_path_in_dir(extract_dir: &Path, environment: &impl Environment) -> Option<String> {
  if environment.path_exists(extract_dir.join("plugin.wasm")) {
    Some("plugin.wasm".to_string())
  } else if environment.path_exists(extract_dir.join("plugin.json")) {
    Some("plugin.json".to_string())
  } else {
    None
  }
}

/// Maps a plugin file path to its kind by extension (`.json` → process, else
/// wasm), matching `NpmSpecifier::plugin_kind`.
fn plugin_kind_from_path(path: &str) -> PluginKind {
  if path.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("json")) {
    PluginKind::Process
  } else {
    PluginKind::Wasm
  }
}

/// Inputs to [`resolve_npm_from_registry`].
pub struct ResolveNpmRegistryOptions<'a> {
  /// The package to resolve. Must carry a concrete version.
  pub specifier: &'a NpmSpecifier,
  /// Expected checksum to verify the tarball against. Ignored when
  /// `establish_checksum` is set (we're computing it, not verifying).
  pub checksum: Option<&'a str>,
  /// Pathless `dprint add`: ignore `specifier.path` and detect the plugin file
  /// (`plugin.wasm` / `plugin.json`) from the extracted package instead.
  pub detect_path: bool,
  /// `dprint add` mode: compute the checksum from the download rather than
  /// requiring one for process plugins. `dprint fmt` leaves this false so a
  /// process plugin without a checksum is still rejected.
  pub establish_checksum: bool,
  pub registry: &'a NpmRegistryResolution,
  /// The dprint config's directory; seeds the `.npmrc` walk when a process
  /// plugin's plugin.json references a per-platform npm package.
  pub config_dir: Option<&'a Path>,
}

/// Resolves an npm plugin from the registry (versioned specifier): ensures the
/// package is extracted in the npm cache (downloading it when it's not), verifies
/// (or establishes) its tarball's checksum, reads the plugin file, and resolves
/// the per-platform binary for process plugins.
pub async fn resolve_npm_from_registry(
  options: ResolveNpmRegistryOptions<'_>,
  downloader: &Downloader<impl Environment>,
) -> Result<NpmResolvedPlugin, NpmResolutionError> {
  let environment = downloader.environment();
  let ResolveNpmRegistryOptions {
    specifier,
    checksum,
    detect_path,
    establish_checksum,
    registry,
    config_dir,
  } = options;
  let version = specifier
    .version
    .as_deref()
    .ok_or(NpmResolutionErrorKind::MissingVersionForRegistry.into_box())?;
  let package = ensure_npm_package_extracted(&specifier.name, version, registry, downloader).await?;
  let tarball_sha256 = package.tarball_checksum;

  // verify the checksum before using anything in the package — unless we're
  // establishing it (add mode), where there's nothing to verify against yet.
  if !establish_checksum {
    if let Some(checksum) = checksum {
      if !tarball_sha256.eq_ignore_ascii_case(checksum) {
        // don't keep what couldn't be verified so that it's downloaded again next time
        remove_npm_package_dir(&package.dir, environment);
        return Err(
          NpmResolutionErrorKind::InvalidChecksum {
            specifier: specifier.display(),
            actual: tarball_sha256,
            expected: checksum.to_string(),
          }
          .into_box(),
        );
      }
    } else if specifier.plugin_kind() != PluginKind::Wasm {
      return Err(
        NpmResolutionErrorKind::MissingChecksum {
          specifier: specifier.display(),
          actual: tarball_sha256,
        }
        .into_box(),
      );
    }
  }

  // read the plugin file in a blocking task since file I/O can be slow
  let extract_dir = package.dir;
  let requested_path = specifier.path.clone();
  let specifier_clone = specifier.clone();
  let environment_clone = environment.clone();
  let (plugin_bytes, local_path, resolved_path) = dprint_core::async_runtime::spawn_blocking(move || -> Result<_, NpmResolutionError> {
    let environment = environment_clone;

    // for a pathless add, pick whichever plugin file the package actually ships.
    let resolved_path = if detect_path {
      detect_plugin_path_in_dir(&extract_dir, &environment).ok_or_else(|| {
        NpmResolutionErrorKind::MissingPluginFileInPackage {
          name: specifier_clone.name.clone(),
        }
        .into_box()
      })?
    } else {
      requested_path
    };

    let plugin_file_path = extract_dir.join(&resolved_path);
    if !environment.path_exists(&plugin_file_path) {
      return Err(
        NpmResolutionErrorKind::MissingPluginFile(missing_plugin_file_message(
          &specifier_clone,
          &format!("npm package {}", specifier_clone.name),
          &extract_dir,
          &environment,
        ))
        .into_box(),
      );
    }
    let plugin_bytes = environment.read_file_bytes(&plugin_file_path).map_err(|err| {
      NpmResolutionErrorKind::ReadFile {
        path: plugin_file_path.clone(),
        err,
      }
      .into_box()
    })?;
    let canonical = environment.canonicalize(&plugin_file_path)?;
    Ok((plugin_bytes, PathSource::new_local(canonical), resolved_path))
  })
  .await??;

  let plugin_kind = plugin_kind_from_path(&resolved_path);

  // process plugins shipped via the npm registry mustn't silently fetch their
  // platform binary over http(s) at format time. For npm references in
  // plugin.json, we get the per-platform package from the npm cache and
  // verify its checksum (same flow as the node_modules path). File/relative
  // references resolve against the extract dir via the standard setup flow.
  let pre_resolved_executable = if plugin_kind == PluginKind::Process {
    resolve_process_plugin_executable_from_registry(&plugin_bytes, config_dir, downloader).await?
  } else {
    None
  };

  Ok(NpmResolvedPlugin {
    plugin_bytes,
    plugin_kind,
    local_path,
    pre_resolved_executable,
    resolved_path,
    tarball_checksum: Some(tarball_sha256),
  })
}

/// Resolves an npm plugin from node_modules (unversioned specifier). For
/// process plugins, the per-platform package referenced by plugin.json is
/// resolved from node_modules too and only otherwise from the npm registry. What's
/// in node_modules isn't verified because how the package manager set it up is
/// trusted.
pub async fn resolve_npm_from_node_modules(
  specifier: &NpmSpecifier,
  config_dir: &Path,
  auto_install: AutoInstallPlugins,
  downloader: &Downloader<impl Environment>,
) -> Result<NpmResolvedPlugin, NpmResolutionError> {
  let environment = downloader.environment();
  let package_dir = match find_package_in_node_modules(&specifier.name, config_dir, environment)? {
    Some(dir) => dir,
    // finding the version to suggest makes a network request
    None if !auto_install.allows_download(specifier.plugin_kind()) => {
      return Err(NpmResolutionErrorKind::NodeModulesMissing(node_modules_missing_message_without_version(specifier)).into_box());
    }
    None => {
      return Err(NpmResolutionErrorKind::NodeModulesMissing(node_modules_missing_message(specifier, Some(config_dir), downloader).await).into_box());
    }
  };
  let plugin_path = package_dir.join(&specifier.path);
  // IMPORTANT: Check this before reading it because a file in the package may be
  // on another machine (see `find_package_in_node_modules`).
  environment.download_policy().ensure_allows_path(environment, &plugin_path, Some(config_dir))?;
  if !environment.path_exists(&plugin_path) {
    return Err(
      NpmResolutionErrorKind::MissingPluginFile(missing_plugin_file_message(
        specifier,
        &package_dir.display().to_string(),
        &package_dir,
        environment,
      ))
      .into_box(),
    );
  }
  let canonical = environment.canonicalize(&plugin_path)?;
  let local_path = PathSource::new_local(canonical.clone());
  let plugin_bytes = environment.read_file_bytes(canonical.as_ref()).map_err(|err| {
    NpmResolutionErrorKind::ReadFile {
      path: canonical.as_ref().to_path_buf(),
      err,
    }
    .into_box()
  })?;

  let pre_resolved_executable = if specifier.plugin_kind() == PluginKind::Process {
    // from the plugin file's real path like node does, which is where a package
    // manager that symlinks packages (ex. pnpm) has the package's dependencies
    let plugin_dir = canonical.parent().ok_or(NpmResolutionErrorKind::MissingParentDir.into_box())?;
    resolve_process_plugin_executable_from_node_modules(&plugin_bytes, plugin_dir.as_ref(), config_dir, auto_install, downloader).await?
  } else {
    None
  };

  Ok(NpmResolvedPlugin {
    plugin_bytes,
    plugin_kind: specifier.plugin_kind(),
    local_path,
    pre_resolved_executable,
    resolved_path: specifier.path.clone(),
    tarball_checksum: None,
  })
}

/// Locates the canonical local path an unversioned npm specifier resolves to,
/// without reading the plugin file or doing process-plugin dep resolution.
/// Sync, so the error here is the bare "not installed" hint — the async
/// resolve path enriches the message with a versioned suggestion via
/// [`node_modules_missing_message`].
pub fn find_npm_plugin_local_path(specifier: &NpmSpecifier, config_dir: &Path, environment: &impl Environment) -> Result<PathSource, NpmResolutionError> {
  let package_dir = find_package_in_node_modules(&specifier.name, config_dir, environment)?
    .ok_or_else(|| NpmResolutionErrorKind::NodeModulesMissing(node_modules_missing_message_without_version(specifier)).into_box())?;
  let plugin_path = package_dir.join(&specifier.path);
  // IMPORTANT: Check this before reading it because a file in the package may be
  // on another machine (see `find_package_in_node_modules`).
  environment.download_policy().ensure_allows_path(environment, &plugin_path, Some(config_dir))?;
  if !environment.path_exists(&plugin_path) {
    return Err(
      NpmResolutionErrorKind::MissingPluginFile(missing_plugin_file_message(
        specifier,
        &package_dir.display().to_string(),
        &package_dir,
        environment,
      ))
      .into_box(),
    );
  }

  let canonical = environment.canonicalize(&plugin_path)?;
  Ok(PathSource::new_local(canonical))
}

/// An npm package's files on disk.
pub struct NpmPackageDir {
  pub dir: PathBuf,
  /// SHA-256 of the tarball the directory was extracted from.
  pub tarball_checksum: String,
  /// Whether the package was downloaded from the registry by this call instead
  /// of being found in the cache.
  pub is_first_download: bool,
}

/// Ensures `name@version` is extracted in the npm cache, downloading it from
/// the registry when it's not there yet, and returns the directory containing
/// the package's files.
///
/// A cached package is used as-is without making any network requests since
/// `name@version` is immutable on npm.
pub async fn ensure_npm_package_extracted(
  name: &str,
  version: &str,
  registry: &NpmRegistryResolution,
  downloader: &Downloader<impl Environment>,
) -> Result<NpmPackageDir, NpmResolutionError> {
  let environment = downloader.environment();
  let registry_segment = registry_dir_segment(&registry.url);
  let extract_dir = get_npm_extract_dir(&registry_segment, name, version, environment);

  // several plugins and configs can use the same package at the same time, so
  // ensure only the first one downloads it and the rest then use what it extracted
  let lock = get_npm_package_lock(&extract_dir);
  let _guard = lock.lock().await;

  if let Some(tarball_checksum) = read_npm_package_dir_checksum(&extract_dir, environment) {
    return Ok(NpmPackageDir {
      dir: extract_dir,
      tarball_checksum,
      is_first_download: false,
    });
  }

  let tarball_bytes = fetch_npm_tarball(name, version, registry, downloader).await?;

  // extract in a blocking task since hashing, tarball decompression and file I/O can be slow
  let environment_clone = environment.clone();
  let dir = extract_dir.clone();
  dprint_core::async_runtime::spawn_blocking(move || -> Result<(), NpmResolutionError> {
    let environment = environment_clone;
    if environment.path_exists(&dir) && read_npm_package_dir_checksum(&dir, &environment).is_none() {
      // the directory doesn't have a recorded checksum (ex. it was extracted by
      // an old version of dprint), so there's no way to know what's in it
      environment
        .remove_dir_all(&dir)
        .map_err(|err| NpmResolutionErrorKind::RemoveDir { path: dir.clone(), err }.into_box())?;
    }
    extract_tarball_to_dir(&tarball_bytes, &get_sha256_checksum(&tarball_bytes), &dir, &environment)
  })
  .await??;

  // use the checksum recorded in the directory instead of the one of what was
  // just downloaded because another process may have extracted it first
  let tarball_checksum =
    read_npm_package_dir_checksum(&extract_dir, environment).ok_or_else(|| NpmResolutionErrorKind::ReadDirChecksum { path: extract_dir.clone() }.into_box())?;

  Ok(NpmPackageDir {
    dir: extract_dir,
    tarball_checksum,
    is_first_download: true,
  })
}

/// Builds the error message for a missing plugin file inside an npm package.
/// When the requested file is `plugin.wasm` (or vice-versa) and the other
/// recognized plugin file is actually present, suggest the corrected
/// specifier so users hit the helpful error instead of "Is the package a
/// dprint plugin?".
fn missing_plugin_file_message(specifier: &NpmSpecifier, package_display: &str, package_dir: &Path, environment: &impl Environment) -> String {
  if let Some(alternate) = alternate_plugin_filename(&specifier.path, package_dir, environment) {
    let suggestion = npm_specifier_with_path(specifier, alternate);
    return format!(
      "Could not find {} in {}. The package contains {} instead — reference it as `{}`.",
      specifier.path, package_display, alternate, suggestion,
    );
  }
  format!("Could not find {} in {}. Is the package a dprint plugin?", specifier.path, package_display)
}

/// If the requested path is one recognized plugin filename and the *other*
/// recognized plugin filename actually exists in the package directory,
/// return that other filename.
fn alternate_plugin_filename(requested: &str, package_dir: &Path, environment: &impl Environment) -> Option<&'static str> {
  let candidate = if requested.eq_ignore_ascii_case("plugin.wasm") {
    "plugin.json"
  } else if requested.eq_ignore_ascii_case("plugin.json") {
    "plugin.wasm"
  } else {
    return None;
  };
  let candidate_path = package_dir.join(candidate);
  // IMPORTANT: Looking it up follows a symlink, which may be to another machine (see `find_package_in_node_modules`).
  if environment
    .download_policy()
    .ensure_allows_path(environment, &candidate_path, Some(package_dir))
    .is_ok()
    && environment.path_exists(&candidate_path)
  {
    Some(candidate)
  } else {
    None
  }
}

/// The specifier as the user would write it with `path` in place of its own,
/// which leaves the default `plugin.wasm` out.
fn npm_specifier_with_path(specifier: &NpmSpecifier, path: &str) -> String {
  NpmSpecifier {
    name: specifier.name.clone(),
    version: specifier.version.clone(),
    path: path.to_string(),
  }
  .display()
}

/// Gets the executable of a process plugin from the npm registry when its
/// manifest (plugin.json) references a per-platform npm package. The package is
/// extracted in the npm cache and its tarball's SHA-256 is verified against the
/// plugin.json checksum. The whole package is extracted (not just the named
/// binary) so the executable can sit alongside any DLLs / data files it ships.
///
/// Returns `None` for an in-package reference (see [`NpmExecutableReference::parse`]).
async fn resolve_process_plugin_executable_from_registry(
  plugin_json_bytes: &[u8],
  config_dir: Option<&Path>,
  downloader: &Downloader<impl Environment>,
) -> Result<Option<PreResolvedProcessPluginExecutable>, NpmResolutionError> {
  let environment = downloader.environment();
  match NpmExecutableReference::parse(plugin_json_bytes, environment)? {
    Some(reference) => Ok(Some(get_npm_cache_executable(reference, config_dir, downloader).await?)),
    None => Ok(None),
  }
}

/// Gets the executable of a process plugin from the npm cache, downloading its
/// package from the registry when it's not there.
async fn get_npm_cache_executable(
  reference: NpmExecutableReference,
  config_dir: Option<&Path>,
  downloader: &Downloader<impl Environment>,
) -> Result<PreResolvedProcessPluginExecutable, NpmResolutionError> {
  let environment = downloader.environment();
  let name = &reference.specifier.name;
  let version = reference.specifier.version.as_deref().ok_or_else(|| {
    NpmResolutionErrorKind::MissingNpmReferenceVersion {
      plugin_name: reference.plugin_name.clone(),
      specifier: reference.specifier.display(),
    }
    .into_box()
  })?;

  let registry = resolve_registry_for_package(name, config_dir, environment)?;
  let package = ensure_npm_package_extracted(name, version, &registry, downloader).await.map_err(|err| {
    NpmResolutionErrorKind::ProcessPluginDependency {
      plugin_name: reference.plugin_name.clone(),
      err,
    }
    .into_box()
  })?;
  if !package.tarball_checksum.eq_ignore_ascii_case(&reference.checksum) {
    // don't keep what couldn't be verified so that it's downloaded again next time
    remove_npm_package_dir(&package.dir, environment);
    return Err(
      NpmResolutionErrorKind::InvalidDependencyChecksum(Box::new(InvalidDependencyChecksumError {
        plugin_name: reference.plugin_name,
        name: name.to_string(),
        version: version.to_string(),
        actual: package.tarball_checksum,
        expected: reference.checksum,
      }))
      .into_box(),
    );
  }

  let executable_path = package.dir.join(&reference.specifier.path);
  if !environment.path_is_file(&executable_path) {
    return Err(
      NpmResolutionErrorKind::MissingDependencyExecutable {
        name: name.to_string(),
        version: version.to_string(),
        plugin_name: reference.plugin_name,
        path: reference.specifier.path,
      }
      .into_box(),
    );
  }

  Ok(PreResolvedProcessPluginExecutable {
    name: reference.plugin_name,
    version: reference.plugin_version,
    executable_path,
    location: NpmExecutableLocation::NpmCache {
      tarball_checksum: reference.checksum,
    },
  })
}

/// Finds the executable of a process plugin in node_modules when its manifest
/// (plugin.json) references a per-platform npm package, which is resolved like
/// node does from the directory of the plugin.json. How node_modules is set up
/// is trusted, so the version and checksum in the plugin.json aren't used.
///
/// The package might not be there (ex. the package manager was told to omit
/// optional dependencies or it's for another architecture that can be emulated),
/// in which case it's from the npm registry and verified with the checksum.
///
/// Returns `None` for an in-package reference (see [`NpmExecutableReference::parse`]).
async fn resolve_process_plugin_executable_from_node_modules(
  plugin_json_bytes: &[u8],
  plugin_dir: &Path,
  config_dir: &Path,
  auto_install: AutoInstallPlugins,
  downloader: &Downloader<impl Environment>,
) -> Result<Option<PreResolvedProcessPluginExecutable>, NpmResolutionError> {
  let environment = downloader.environment();
  let Some(reference) = NpmExecutableReference::parse(plugin_json_bytes, environment)? else {
    return Ok(None);
  };
  let name = &reference.specifier.name;
  let Some(package_dir) = find_package_in_node_modules(name, plugin_dir, environment)? else {
    let package_name = name.clone();
    let plugin_name = reference.plugin_name.clone();
    if !auto_install.allows_download(PluginKind::Process) && !reference.is_in_npm_cache(config_dir, environment)? {
      return Err(
        NpmResolutionErrorKind::MissingNodeModulesDependency {
          name: package_name,
          plugin_name,
          err: NpmResolutionErrorKind::AutoInstall(not_installed_error()).into_box(),
        }
        .into_box(),
      );
    }
    return Ok(Some(get_npm_cache_executable(reference, Some(config_dir), downloader).await.map_err(
      |err| {
        NpmResolutionErrorKind::MissingNodeModulesDependency {
          name: package_name,
          plugin_name,
          err,
        }
        .into_box()
      },
    )?));
  };
  let executable_path = package_dir.join(&reference.specifier.path);
  // IMPORTANT: Check this before looking it up because a file in the package may
  // be on another machine (see `find_package_in_node_modules`).
  environment
    .download_policy()
    .ensure_allows_path(environment, &executable_path, Some(plugin_dir))?;
  let Some(executable_path) = environment
    .canonicalize(&executable_path)
    .ok()
    .map(|path| path.into_path_buf())
    .filter(|path| environment.path_is_file(path))
  else {
    return Err(
      NpmResolutionErrorKind::MissingNodeModulesDependencyExecutable {
        package_dir,
        plugin_name: reference.plugin_name,
        path: reference.specifier.path,
      }
      .into_box(),
    );
  };

  Ok(Some(PreResolvedProcessPluginExecutable {
    name: reference.plugin_name,
    version: reference.plugin_version,
    executable_path,
    location: NpmExecutableLocation::InPlace,
  }))
}

/// A process plugin manifest's (plugin.json) reference to the npm package that
/// has the executable for the current platform.
struct NpmExecutableReference {
  plugin_name: String,
  plugin_version: String,
  specifier: NpmSpecifier,
  /// Checksum of the npm package's tarball.
  checksum: String,
}

impl NpmExecutableReference {
  /// Returns `None` for in-package relative references so the caller falls back
  /// to the standard flow (resolved against plugin.json's directory). Network
  /// (`http(s)://`), `file://`, absolute, home (`~/`), and parent-escaping
  /// (`..`) references are rejected so an npm-installed plugin can't silently
  /// fetch from the network or reach a file outside its own package — see
  /// [`bail_if_disallowed_reference`].
  fn parse(plugin_json_bytes: &[u8], environment: &impl Environment) -> Result<Option<Self>, NpmResolutionError> {
    use crate::plugins::implementations::get_process_plugin_os_path;
    use crate::plugins::implementations::parse_process_plugin_file;

    let plugin_file = parse_process_plugin_file(plugin_json_bytes).map_err(|err| NpmResolutionErrorKind::ParsePluginManifest { err }.into_box())?;
    let os_path = get_process_plugin_os_path(&plugin_file, environment)?;

    if !os_path.reference.starts_with("npm:") {
      bail_if_disallowed_reference(&plugin_file.name, &os_path.reference)?;
      return Ok(None);
    }

    // the executable in an npm package is run in place, so it's what runs
    if os_path.command.is_some() {
      return Err(
        NpmResolutionErrorKind::NpmReferenceWithCommand {
          plugin_name: plugin_file.name.clone(),
          specifier: os_path.reference.clone(),
        }
        .into_box(),
      );
    }
    let Some(checksum) = os_path.checksum.clone() else {
      return Err(
        NpmResolutionErrorKind::MissingNpmReferenceChecksum {
          plugin_name: plugin_file.name.clone(),
          specifier: os_path.reference.clone(),
        }
        .into_box(),
      );
    };
    Ok(Some(NpmExecutableReference {
      specifier: crate::utils::parse_npm_specifier(&os_path.reference)?.specifier,
      checksum,
      plugin_name: plugin_file.name,
      plugin_version: plugin_file.version,
    }))
  }

  fn is_in_npm_cache(&self, config_dir: &Path, environment: &impl Environment) -> Result<bool, UntrustedDownloadError> {
    let Some(version) = &self.specifier.version else {
      return Ok(false);
    };
    let registry = resolve_registry_for_package(&self.specifier.name, Some(config_dir), environment)?;
    Ok(is_npm_package_extracted(&self.specifier.name, version, &registry, environment))
  }
}

/// Fetches the tarball of `name@version` from `registry`.
async fn fetch_npm_tarball(
  name: &str,
  version: &str,
  registry: &NpmRegistryResolution,
  downloader: &Downloader<impl Environment>,
) -> Result<Vec<u8>, NpmResolutionError> {
  let environment = downloader.environment();
  let packument_url_str = get_packument_url(&registry.url, name);
  let packument_url = url::Url::parse(&packument_url_str).map_err(|err| {
    NpmResolutionErrorKind::ParsePackumentUrl {
      url: packument_url_str.clone(),
      err,
    }
    .into_box()
  })?;
  log_debug!(environment, "Fetching npm packument: {}", packument_url);
  let (_, packument_file) = downloader
    .download_file_err_404(&packument_url, registry.packument_download_options(&packument_url))
    .await
    .map_err(|err| NpmResolutionErrorKind::FetchPackument { name: name.to_string(), err }.into_box())?;
  let packument: serde_json::Value =
    serde_json::from_slice(&packument_file.content).map_err(|err| NpmResolutionErrorKind::ParsePackument { name: name.to_string(), err }.into_box())?;
  warn_if_deprecated(&packument, name, version, environment);

  let tarball_url_str = get_tarball_url_from_packument(&packument, version, name)?;
  let tarball_url = url::Url::parse(&tarball_url_str).map_err(|err| {
    NpmResolutionErrorKind::ParseTarballUrl {
      url: tarball_url_str.clone(),
      err,
    }
    .into_box()
  })?;
  log_debug!(environment, "Downloading npm tarball: {}", tarball_url);
  let tarball_options = registry.tarball_download_options(&packument_url, &tarball_url);
  let (_, tarball_file) = downloader.download_file_err_404(&tarball_url, tarball_options).await.map_err(|err| {
    NpmResolutionErrorKind::DownloadTarball {
      name: name.to_string(),
      version: version.to_string(),
      err,
    }
    .into_box()
  })?;

  Ok(tarball_file.content)
}

/// An npm-installed process plugin must ship its per-platform binary inside
/// the package and reference it by a relative path (or fetch it from another
/// npm package via an `npm:` specifier, handled before this is called). Reject
/// every other reference: a network URL would let the plugin silently fetch an
/// unverified-at-config-time binary, and a `file://` / absolute / home /
/// parent-escaping path would point outside the package at an arbitrary file
/// already on the machine.
fn bail_if_disallowed_reference(plugin_name: &str, reference: &str) -> Result<(), NpmResolutionError> {
  if is_network_reference(reference) {
    return Err(
      NpmResolutionErrorKind::DisallowedNetworkReference {
        plugin_name: plugin_name.to_string(),
        reference: reference.to_string(),
      }
      .into_box(),
    );
  }
  if escapes_package_dir(reference) {
    return Err(
      NpmResolutionErrorKind::DisallowedExternalReference {
        plugin_name: plugin_name.to_string(),
        reference: reference.to_string(),
      }
      .into_box(),
    );
  }
  Ok(())
}

/// True for an `http(s)://` reference (an absolute URL whose scheme is http or
/// https). Relative paths don't parse as a base URL, so they aren't matched.
fn is_network_reference(reference: &str) -> bool {
  url::Url::parse(reference)
    .ok()
    .filter(|u| !u.cannot_be_a_base())
    .map(|u| matches!(u.scheme(), "http" | "https"))
    .unwrap_or(false)
}

/// True for references that resolve outside the package directory: `file://`
/// URLs, absolute paths (POSIX `/…`, UNC / rooted `\…`, Windows `C:\…` /
/// `C:/…`), home-directory (`~/…`) paths, and relative paths containing a
/// `..` component. Plain in-package relative paths are not matched.
fn escapes_package_dir(reference: &str) -> bool {
  if reference == "~" || reference.starts_with("~/") {
    return true;
  }
  if is_absolute_reference(reference) {
    return true;
  }
  if reference.split(['/', '\\']).any(|segment| segment == "..") {
    return true;
  }
  url::Url::parse(reference)
    .ok()
    .filter(|u| !u.cannot_be_a_base())
    .map(|u| u.scheme() == "file")
    .unwrap_or(false)
}

fn is_absolute_reference(reference: &str) -> bool {
  let bytes = reference.as_bytes();
  // POSIX absolute, or UNC / drive-relative-rooted on Windows
  if matches!(bytes.first(), Some(b'/' | b'\\')) {
    return true;
  }
  // Windows drive path: `C:\…` or `C:/…`
  let chars: Vec<char> = reference.chars().take(3).collect();
  matches!(chars.first(), Some(c) if c.is_ascii_alphabetic()) && matches!(chars.get(1), Some(':')) && matches!(chars.get(2), Some('/' | '\\'))
}

pub fn is_npm_package_extracted(name: &str, version: &str, registry: &NpmRegistryResolution, environment: &impl Environment) -> bool {
  let extract_dir = get_npm_extract_dir(&registry_dir_segment(&registry.url), name, version, environment);
  read_npm_package_dir_checksum(&extract_dir, environment).is_some()
}

/// Returns the directory where an npm package tarball should be extracted.
/// Namespaced by the registry so the same name@version from different registries
/// (e.g. public npmjs.org vs a private registry) do not collide.
///
/// A scoped package is in a directory for its scope (ex. `@scope/name@1.0.0`).
pub(super) fn get_npm_extract_dir(registry_segment: &str, package_name: &str, version: &str, environment: &impl Environment) -> PathBuf {
  let mut dir = environment.get_cache_dir().join("npm").join(registry_segment);
  let (scope, name) = match package_name.split_once('/') {
    Some((scope, name)) => (Some(scope), name),
    None => (None, package_name),
  };
  if let Some(scope) = scope {
    dir.push(scope);
  }
  dir.push(format!("{}@{}", name, version));
  dir
}

thread_local! {
  static NPM_PACKAGE_LOCKS: RefCell<HashMap<PathBuf, Rc<tokio::sync::Mutex<()>>>> = Default::default();
}

/// Gets the lock to hold in this process while downloading and extracting a
/// package to the provided directory.
fn get_npm_package_lock(extract_dir: &Path) -> Rc<tokio::sync::Mutex<()>> {
  NPM_PACKAGE_LOCKS.with_borrow_mut(|locks| locks.entry(extract_dir.to_path_buf()).or_default().clone())
}

/// Name of the file in a package's directory in the npm cache that has the
/// SHA-256 of the tarball the directory was extracted from.
///
/// It's what a checksum in a plugin specifier is verified against when the
/// extracted directory is reused and what lets `dprint add` skip downloading
/// the tarball. The file is written into the directory before the directory is
/// moved into place, so a package's directory and its checksum always appear
/// together and can't get out of sync with each other.
const NPM_PACKAGE_META_FILE_NAME: &str = ".dprint-npm-meta.json";

/// Reads the checksum of the tarball a package's directory in the npm cache
/// was extracted from, or `None` if the directory doesn't exist or doesn't
/// have one recorded.
pub(super) fn read_npm_package_dir_checksum(extract_dir: &Path, environment: &impl Environment) -> Option<String> {
  let text = environment.read_file(extract_dir.join(NPM_PACKAGE_META_FILE_NAME)).ok()?;
  let value: serde_json::Value = serde_json::from_str(&text).ok()?;
  Some(value.get("tarballChecksum")?.as_str()?.to_string())
}

/// Removes a package's directory from the npm cache.
///
/// The recorded checksum is removed first so that a directory which was only
/// partially removed (ex. a file in it is in use) isn't considered to be a
/// package that can be used.
pub(super) fn remove_npm_package_dir(extract_dir: &Path, environment: &impl Environment) {
  let _ = environment.remove_file(extract_dir.join(NPM_PACKAGE_META_FILE_NAME));
  environment.try_remove_dir_all(extract_dir);
}

/// Returns a filesystem- and key-safe segment identifying a registry by host
/// (and port, if non-default). A registry at a path on its host (ex.
/// `https://example.com/npm/internal/`) also gets a hash of the url so the
/// registries of a host don't share a directory. For URLs we can't parse or
/// that have no host, falls back to `unknown_<hash>` so distinct unparseable
/// URLs land in different cache directories instead of colliding under a
/// shared `unknown`.
pub(super) fn registry_dir_segment(registry_url: &str) -> String {
  let url_hash = || format!("{:016x}", crate::utils::get_bytes_hash(registry_url.trim_end_matches('/').as_bytes()));
  let Ok(url) = url::Url::parse(registry_url) else {
    return format!("unknown_{}", url_hash());
  };
  let Some(host) = url.host_str() else {
    return format!("unknown_{}", url_hash());
  };
  let mut segment = match url.port() {
    Some(port) => format!("{host}_{port}"),
    None => host.to_string(),
  };
  if !url.path().trim_matches('/').is_empty() {
    segment.push('_');
    segment.push_str(&url_hash());
  }
  segment
}

/// Extracts an npm tarball to a directory on disk.
///
/// Idempotent and concurrency-safe:
/// - If `dest_dir` already exists, returns immediately. `name@version` is
///   immutable on npm, and `dest_dir` only appears after a complete extract
///   (we populate a temp dir first, then rename), so existence implies a
///   prior successful extract.
/// - Each call uses a uniquely-named temp dir, so two concurrent extracts
///   (different processes, or otherwise outside the in-process fs lock pool)
///   never trample each other's intermediate state.
/// - If the final rename fails because a racing extract finished first, we
///   discard our copy and use the winner's `dest_dir`.
///
/// Strips the first path component (usually `package/`) from each entry and
/// records the tarball's checksum in the directory.
fn extract_tarball_to_dir(tarball_bytes: &[u8], tarball_sha256: &str, dest_dir: &Path, environment: &impl Environment) -> Result<(), NpmResolutionError> {
  use crate::utils::fs::get_atomic_path;

  if environment.path_exists(dest_dir) {
    return Ok(());
  }

  let temp_dir = get_atomic_path(environment, dest_dir);
  environment.mk_dir_all(&temp_dir)?;

  let result = extract_tarball_to_dir_inner(tarball_bytes, &temp_dir, environment).and_then(|()| {
    // written after extracting so it's this file and not one in the tarball
    let json = serde_json::json!({ "tarballChecksum": tarball_sha256 });
    environment.write_file(temp_dir.join(NPM_PACKAGE_META_FILE_NAME), &json.to_string())?;
    Ok(())
  });
  if let Err(err) = result {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err);
  }

  match environment.rename(&temp_dir, dest_dir) {
    Ok(()) => Ok(()),
    Err(err) => {
      if environment.path_exists(dest_dir) {
        // another concurrent extract finished first — discard our copy and
        // use theirs (immutable name@version means contents are equivalent)
        environment.try_remove_dir_all(&temp_dir);
        Ok(())
      } else {
        environment.try_remove_dir_all(&temp_dir);
        Err(err.into())
      }
    }
  }
}

fn extract_tarball_to_dir_inner(tarball_bytes: &[u8], output_dir: &Path, environment: &impl Environment) -> Result<(), NpmResolutionError> {
  let decoder = GzDecoder::new(tarball_bytes);
  let mut archive = Archive::new(decoder);
  // npm tarballs wrap every entry under a single top-level directory (usually
  // "package/"). Lock in that wrapper from the first entry and reject any
  // entry that doesn't share it, otherwise files outside the wrapper would
  // be silently dropped.
  let mut wrapper: Option<std::ffi::OsString> = None;
  let mut files_written: usize = 0;

  for entry in archive.entries().map_err(|err| NpmResolutionErrorKind::ReadTarballEntries(err).into_box())? {
    let mut entry = entry.map_err(|err| NpmResolutionErrorKind::ReadTarballEntry(err).into_box())?;
    let entry_type = entry.header().entry_type();

    // skip symlinks, hardlinks, and other special entries
    match entry_type {
      tar::EntryType::Regular | tar::EntryType::Directory => {}
      tar::EntryType::Symlink | tar::EntryType::Link => {
        // npm doesn't support symlinks/hardlinks in packages
        continue;
      }
      tar::EntryType::XGlobalHeader => continue,
      _ => continue,
    }

    let path = entry
      .path()
      .map_err(|err| NpmResolutionErrorKind::ReadTarballEntryPath(err).into_box())?
      .to_path_buf();

    // GNU tar prefixes entries with `./` by default; skip those leading
    // `CurDir`s so the wrapper-detection sees the real first directory.
    let mut components = path.components().peekable();
    while let Some(std::path::Component::CurDir) = components.peek() {
      components.next();
    }
    let Some(first) = components.next() else {
      continue;
    };
    // require a normal directory component as the wrapper. Absolute paths
    // (RootDir / Prefix) and `..` (ParentDir) at the top of an entry would
    // otherwise pin `wrapper` to a value we'd silently apply to subsequent
    // entries, mis-shaping the extract.
    let std::path::Component::Normal(first_name) = first else {
      return Err(NpmResolutionErrorKind::NonRelativeTarballEntry(path).into_box());
    };
    let first_os = first_name.to_os_string();
    match &wrapper {
      None => wrapper = Some(first_os),
      Some(existing) if existing == &first_os => {}
      Some(existing) => {
        return Err(
          NpmResolutionErrorKind::InconsistentTarballWrapper {
            expected: existing.to_string_lossy().into_owned(),
            found: path,
          }
          .into_box(),
        );
      }
    }

    let relative: PathBuf = components.collect();
    if relative.as_os_str().is_empty() {
      continue;
    }

    let dest_path = output_dir.join(&relative);

    // path traversal check: ensure the resolved path stays within the output directory
    let normalized = normalize_path(&dest_path);
    if !normalized.starts_with(output_dir) {
      return Err(NpmResolutionErrorKind::TarballEntryOutsideDir(path).into_box());
    }

    if entry_type == tar::EntryType::Directory {
      environment.mk_dir_all(&dest_path)?;
      continue;
    }

    // regular file
    if let Some(parent) = dest_path.parent() {
      environment.mk_dir_all(parent)?;
    }

    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut bytes)?;
    environment.write_file_bytes(&dest_path, &bytes)?;
    files_written += 1;

    // preserve executable permissions on unix
    #[cfg(unix)]
    if let Ok(mode) = entry.header().mode()
      && mode != 0o644
    {
      use sys_traits::FsSetPermissions;
      environment
        .fs_set_permissions(&dest_path, mode & 0o755)
        .map_err(|err| NpmResolutionErrorKind::SetPermissions { path: dest_path.clone(), err }.into_box())?;
    }
  }

  if files_written == 0 {
    return Err(NpmResolutionErrorKind::EmptyTarball.into_box());
  }

  Ok(())
}

/// Normalizes a path by resolving `.` and `..` components without accessing the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
  let mut result = PathBuf::new();
  for component in path.components() {
    match component {
      std::path::Component::ParentDir => {
        result.pop();
      }
      std::path::Component::CurDir => {}
      other => result.push(other),
    }
  }
  result
}

/// Resolves the npm registry URL and credentials for a package, checking (in order):
/// 1. NPM_CONFIG_REGISTRY env var (no credentials)
/// 2. .npmrc files walking up from `start_dir` — keep walking past `.npmrc`s
///    that don't apply to this package's scope
/// 3. ~/.npmrc
/// 4. https://registry.npmjs.org (no credentials)
///
/// The proxy is resolved separately from these (see [`NpmrcChain::proxy`]),
/// since it's often configured in a different place than the registry.
///
/// Reads the `.npmrc` files on every call. Callers resolving several packages
/// from the same directory should load an [`NpmrcChain`] once instead.
///
/// It errors when an `.npmrc` file that could set them couldn't be read
/// without asking the user (see [`NpmrcChain::load`]).
pub fn resolve_registry_for_package(
  package_name: &str,
  start_dir: Option<&Path>,
  environment: &impl Environment,
) -> Result<NpmRegistryResolution, UntrustedDownloadError> {
  NpmrcChain::load(start_dir, environment).registry_for_package(package_name, environment)
}

pub fn is_default_registry(url: &str) -> bool {
  url.trim_end_matches('/') == deno_npmrc::NPM_DEFAULT_REGISTRY.trim_end_matches('/')
}

/// The `.npmrc` files that apply to a directory, nearest first: those found
/// walking up from the start directory, then the user-level `~/.npmrc`. Only
/// the user-level one is the user's own, which is what a proxy is trusted
/// from (see `NpmrcProxy`).
///
/// Each file is read once on load so the registry, proxy and `min-release-age`
/// lookups share the reads instead of each walking the directory tree, and so
/// a caller can resolve many packages from the same directory without reading
/// the files again.
pub struct NpmrcChain {
  files: Vec<NpmrcEntry>,
}

enum NpmrcEntry {
  Read(NpmrcFile),
  /// A file on another machine that the download policy doesn't allow
  /// reading without asking the user, which is what's asked about (see
  /// `UntrustedDownloadError`).
  Unread {
    download: String,
  },
}

struct NpmrcFile {
  path: PathBuf,
  /// Whether it's the user-level `~/.npmrc`, which is the user's own, unlike
  /// one in the project or another of its ancestor directories.
  is_users: bool,
  text: String,
  /// `None` when the file couldn't be parsed, in which case the settings that
  /// go through the parser treat the file as not setting them.
  parsed: Option<deno_npmrc::NpmRc>,
}

impl NpmrcChain {
  /// Loads the `.npmrc` files of the start directory and its ancestors, and
  /// then the user's own.
  ///
  /// IMPORTANT: A file that isn't the user's own isn't read when it's on
  /// another machine (ex. a symlink to a UNC path or into `/net`) that the
  /// download policy doesn't allow reading without asking, because reading it
  /// contacts the machine. One on the same share as the start directory is
  /// read. It isn't ignored though, because it may set where packages are
  /// downloaded from (ex. a company's registry for a scope), so what it could
  /// set fails to resolve with an `UntrustedDownloadError` for it until the
  /// user allows reading it, instead of resolving to what the CLI wouldn't
  /// (ex. a package on the public registry with the name of a company's).
  pub fn load(start_dir: Option<&Path>, environment: &impl Environment) -> Self {
    let home_dir = environment.get_home_dir();
    let ancestor_paths = start_dir.map(|start_dir| environment.download_policy().ancestor_paths(start_dir));
    let mut files = Vec::new();
    let mut load_dir = |dir: &Path| {
      let path = dir.join(".npmrc");
      let is_users = home_dir.as_ref().is_some_and(|home_dir| dir == home_dir.as_ref());
      if !is_users
        && let Some(ancestor_paths) = &ancestor_paths
        && let Err(err) = ancestor_paths.ensure_allows(environment, &path, start_dir)
      {
        log_debug!(environment, "Not reading {} without asking because it's on another machine.", path.display());
        files.push(NpmrcEntry::Unread { download: err.download });
        return;
      }
      if let Ok(text) = environment.read_file(&path) {
        let parsed = deno_npmrc::NpmRc::parse(environment, &text).ok();
        files.push(NpmrcEntry::Read(NpmrcFile { path, is_users, text, parsed }));
      }
    };
    // what's above the root of a share isn't on it (ex. `/net/.npmrc` is a host named `.npmrc`)
    let ancestor_dirs = ancestor_paths
      .as_ref()
      .map(|ancestor_paths| ancestor_paths.ancestors(environment))
      .unwrap_or_default();
    for dir in &ancestor_dirs {
      load_dir(dir);
    }
    // the user-level file is only a fallback, so when the walk already went
    // through the home directory there's nothing more it could set
    if let Some(home_dir) = &home_dir
      && !ancestor_dirs.iter().any(|dir| *dir == home_dir.as_ref())
    {
      load_dir(home_dir.as_ref());
    }
    NpmrcChain { files }
  }

  /// Resolves the registry URL, credentials and proxy for a package. See
  /// [`resolve_registry_for_package`] for the precedence.
  ///
  /// It errors when a file that wasn't read could set them (see `load`).
  pub fn registry_for_package(&self, package_name: &str, environment: &impl Environment) -> Result<NpmRegistryResolution, UntrustedDownloadError> {
    Ok(NpmRegistryResolution {
      proxy: self.proxy(environment)?,
      ..self.registry_without_proxy(package_name, environment)?
    })
  }

  /// Gets whether a file wasn't read because reading it needs to be allowed
  /// (see `load`), so the chain needs to be loaded again once it is.
  pub fn has_unread_files(&self) -> bool {
    self.files.iter().any(|entry| matches!(entry, NpmrcEntry::Unread { .. }))
  }

  /// Reads `min-release-age` (a whole number of days) from the nearest .npmrc
  /// that sets it. Unlike the registry, which is resolved per package, this is a
  /// single value, so the first file setting it wins. A file that wasn't read
  /// doesn't set it, which is only in the editors, which don't use it.
  pub fn min_release_age_days(&self) -> Option<u64> {
    self.files.iter().find_map(|entry| match entry {
      NpmrcEntry::Read(file) => file.parsed.as_ref()?.min_release_age_days,
      NpmrcEntry::Unread { .. } => None,
    })
  }

  /// Gets the first value that a file sets, nearest first, which is an error
  /// when a file that wasn't read comes before it because it could set it.
  fn find_set<T>(&self, get: impl Fn(&NpmrcFile) -> Option<T>) -> Result<Option<T>, UntrustedDownloadError> {
    for entry in &self.files {
      match entry {
        NpmrcEntry::Read(file) => {
          if let Some(value) = get(file) {
            return Ok(Some(value));
          }
        }
        NpmrcEntry::Unread { download } => {
          return Err(UntrustedDownloadError { download: download.clone() });
        }
      }
    }
    Ok(None)
  }

  fn registry_without_proxy(&self, package_name: &str, environment: &impl Environment) -> Result<NpmRegistryResolution, UntrustedDownloadError> {
    // env vars take precedence over .npmrc — but they only set the URL,
    // never auth, so we can return immediately.
    if let Some(registry) = environment.env_var("NPM_CONFIG_REGISTRY") {
      let registry = registry.to_string_lossy().to_string();
      return Ok(NpmRegistryResolution {
        url: registry.trim_end_matches('/').to_string(),
        auth_header: None,
        proxy: None,
      });
    }

    // the nearest .npmrc that applies to this package wins
    if let Some(info) = self.find_set(|file| resolve_registry_from_npmrc(package_name, file.parsed.as_ref()?, environment))? {
      return Ok(info);
    }

    Ok(NpmRegistryResolution {
      url: deno_npmrc::NPM_DEFAULT_REGISTRY.to_string(),
      auth_header: None,
      proxy: None,
    })
  }

  /// Resolves the proxy npm is configured to use, checking (in order):
  /// 1. NPM_CONFIG_HTTPS_PROXY and NPM_CONFIG_PROXY env vars
  /// 2. .npmrc files walking up from the start directory
  /// 3. ~/.npmrc
  ///
  /// `https-proxy` is preferred over `proxy` like npm does for registry
  /// requests. Returns `None` when npm has no proxy configured, in which case
  /// requests fall back to the proxy environment variables (ex. `HTTPS_PROXY`)
  /// like any other request dprint makes. The same goes for a proxy that can't
  /// be used (ex. one with an unknown scheme), since failing every request
  /// because of an npm setting would be worse than not following it.
  ///
  /// A proxy from an `.npmrc` file other than `~/.npmrc` has its setting so
  /// that the editors only send downloads through it once the user allows it
  /// (see `NpmrcProxy`).
  fn proxy(&self, environment: &impl Environment) -> Result<Option<NpmProxy>, UntrustedDownloadError> {
    // npm matches these regardless of their casing
    let env_var = |name: &str| {
      let value = environment.env_var(name).or_else(|| environment.env_var(&name.to_lowercase()))?;
      let value = value.to_string_lossy().trim().to_string();
      if value.is_empty() { None } else { Some(value) }
    };
    let env_proxy = env_var("NPM_CONFIG_HTTPS_PROXY")
      .map(|url| (url, "NPM_CONFIG_HTTPS_PROXY"))
      .or_else(|| env_var("NPM_CONFIG_PROXY").map(|url| (url, "NPM_CONFIG_PROXY")));
    if let Some((url, name)) = env_proxy
      && let Some(proxy) = to_usable_proxy(url, env_var("NPM_CONFIG_NOPROXY"), name, environment)
    {
      return Ok(Some(proxy));
    }

    self.find_set(|file| resolve_proxy_from_npmrc(file, environment))
  }
}

/// Resolves the registry for a package from a parsed .npmrc file. Returns
/// `None` if it doesn't configure a registry that applies to this package (so
/// the caller keeps walking).
fn resolve_registry_from_npmrc(package_name: &str, npmrc: &deno_npmrc::NpmRc, environment: &impl Environment) -> Option<NpmRegistryResolution> {
  // figure out whether this .npmrc actually applies to this package — either
  // a scope registry matching the package's scope, or a default registry.
  let scope = scope_of(package_name);
  let has_default = npmrc.registry.is_some();
  let has_scope = scope.is_some_and(|s| npmrc.scope_registries.contains_key(s));
  if !has_default && !has_scope {
    return None;
  }

  let default_url = url::Url::parse(deno_npmrc::NPM_DEFAULT_REGISTRY).unwrap();
  let registry_url = deno_npmrc::NpmRegistryUrl {
    url: default_url,
    from_env: false,
  };
  let resolved = npmrc.as_resolved(&registry_url).ok()?;
  let url = resolved.get_registry_url(package_name).as_str().trim_end_matches('/').to_string();
  let auth_header = compute_auth_header(resolved.get_registry_config(package_name).as_ref(), environment);

  Some(NpmRegistryResolution { url, auth_header, proxy: None })
}

/// Reads the proxy from a single .npmrc file, or `None` when it doesn't set
/// one (so the caller keeps walking).
fn resolve_proxy_from_npmrc(file: &NpmrcFile, environment: &impl Environment) -> Option<NpmProxy> {
  let read_value = |key: &str| {
    let setting = read_npmrc_value(&file.text, key)?;
    let value = expand_npmrc_env_vars(&setting, environment)?;
    Some((setting, value))
  };
  let (setting, url) = read_value("https-proxy").or_else(|| read_value("proxy"))?;
  let no_proxy = read_value("noproxy").map(|(_, value)| value);
  let source = file.path.display().to_string();
  if file.is_users {
    return to_usable_proxy(url, no_proxy, &source, environment);
  }
  // the setting is what's shown (see `is_proxy_url`)
  if setting.chars().any(char::is_whitespace) || !is_proxy_url(&url) {
    log_warn!(
      environment,
      "Ignoring the npm proxy setting in {} because it isn't the url of a proxy (a scheme, a host, and optionally a port and credentials).",
      source,
    );
    return None;
  }
  let mut proxy = to_usable_proxy(url, no_proxy, &source, environment)?;
  proxy.npmrc = Some(NpmrcProxy { npmrc_path: source, setting });
  Some(proxy)
}

/// Gets the proxy of a setting (`source` is the file or environment variable
/// it's from), which is `None` when its scheme isn't supported.
fn to_usable_proxy(url: String, no_proxy: Option<String>, source: &str, environment: &impl Environment) -> Option<NpmProxy> {
  let is_supported = match url.split_once("://") {
    Some((scheme, _)) => is_supported_proxy_scheme(&scheme.to_ascii_lowercase()),
    None => true,
  };
  if !is_supported {
    log_warn!(environment, "Ignoring the npm proxy setting in {} because its scheme isn't supported.", source);
    return None;
  }
  Some(NpmProxy { url, no_proxy, npmrc: None })
}

/// Gets whether the setting is the url of a proxy, which only has a supported
/// scheme (or none, which is `http`), a host, and optionally a port and
/// credentials (ex. `http://user:pass@proxy.example:8080`), because a proxy
/// doesn't use anything else.
///
/// IMPORTANT: The proxy of an `.npmrc` file other than the user's own is shown
/// to the user to approve it (see `NpmrcProxy`), so this has the project not
/// be able to put other text in the message with it (ex. a sentence after the
/// url, which a url parser would make part of its path). It's only for those
/// because npm uses a proxy with a path, so the user's own settings may have
/// one (ex. `http://proxy.corp:3128/squid`).
fn is_proxy_url(url: &str) -> bool {
  if url.chars().any(char::is_whitespace) {
    return false;
  }
  let parsed = match url.contains("://") {
    true => url::Url::parse(url),
    false => url::Url::parse(&format!("http://{}", url)),
  };
  let Ok(parsed) = parsed else {
    return false;
  };
  is_supported_proxy_scheme(parsed.scheme())
    && parsed.host_str().is_some_and(|host| !host.is_empty())
    && matches!(parsed.path(), "" | "/")
    && parsed.query().is_none()
    && parsed.fragment().is_none()
}

fn is_supported_proxy_scheme(scheme: &str) -> bool {
  matches!(scheme, "http" | "https" | "socks" | "socks4" | "socks4a" | "socks5" | "socks5h")
}

/// Replaces `${VAR}` in an .npmrc value with the environment variable's value
/// like npm does. Returns `None` when one isn't set, since what's left over
/// wouldn't be a usable value.
fn expand_npmrc_env_vars(value: &str, environment: &impl Environment) -> Option<String> {
  let mut result = String::new();
  let mut remaining = value;
  while let Some((before, after)) = remaining.split_once("${") {
    let (name, after) = after.split_once('}')?;
    result.push_str(before);
    result.push_str(&environment.env_var(name)?.to_string_lossy());
    remaining = after;
  }
  result.push_str(remaining);
  Some(result)
}

/// Reads a top-level setting from the text of an .npmrc file, where the last
/// occurrence wins. A setting without a value (or set to `null`/`false`, which
/// is how npm represents one that's turned off) is treated as not being set.
fn read_npmrc_value(text: &str, key: &str) -> Option<String> {
  let value = text
    .lines()
    .map(|line| line.trim())
    .filter(|line| !line.starts_with(';') && !line.starts_with('#'))
    .filter_map(|line| line.split_once('='))
    .filter(|(line_key, _)| line_key.trim() == key)
    .map(|(_, value)| value.trim().trim_matches(|c| c == '"' || c == '\'').trim())
    .next_back()?;
  if value.is_empty() || value == "null" || value == "false" {
    None
  } else {
    Some(value.to_string())
  }
}

/// Returns the scope (without the `@`) for a scoped package, or `None` for
/// unscoped packages.
fn scope_of(package_name: &str) -> Option<&str> {
  package_name.strip_prefix('@')?.split_once('/').map(|(scope, _)| scope)
}

/// Builds an HTTP `Authorization` header value from a registry's `.npmrc`
/// credentials. Supports `_authToken` (Bearer), `_auth` (Basic), and the
/// `username` + `_password` pair (Basic, base64-encoded here — npm stores
/// `_password` itself as base64 over the cleartext password). Warns when
/// credentials are configured but unusable rather than silently sending
/// an unauthenticated request, since the resulting 401 from the registry
/// is otherwise hard to trace back to a misconfigured `.npmrc`.
fn compute_auth_header(config: &RegistryConfig, environment: &impl Environment) -> Option<String> {
  use base64::Engine;
  if let Some(token) = &config.auth_token {
    return Some(format!("Bearer {}", token));
  }
  if let Some(auth) = &config.auth {
    return Some(format!("Basic {}", auth));
  }
  if let (Some(username), Some(password_b64)) = (&config.username, &config.password) {
    // npm stores `_password` as base64 of the cleartext password; we need to
    // send `Basic base64(username:password)`. Decode then re-encode.
    let password_bytes = match base64::engine::general_purpose::STANDARD.decode(password_b64.as_bytes()) {
      Ok(bytes) => bytes,
      Err(err) => {
        log_warn!(
          environment,
          "Ignoring .npmrc _password for user '{}': not valid base64 ({}). Request will be sent unauthenticated.",
          username,
          err,
        );
        return None;
      }
    };
    let password = match String::from_utf8(password_bytes) {
      Ok(s) => s,
      Err(_) => {
        log_warn!(
          environment,
          "Ignoring .npmrc _password for user '{}': decoded bytes are not valid UTF-8. Request will be sent unauthenticated.",
          username,
        );
        return None;
      }
    };
    let credentials = format!("{}:{}", username, password);
    return Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())));
  }
  // username without _password (or vice versa) is a partial config; warn so
  // the user knows we saw it and chose not to use it.
  if config.username.is_some() || config.password.is_some() {
    log_warn!(
      environment,
      "Ignoring .npmrc credentials: 'username' and '_password' must both be set (saw only one). Request will be sent unauthenticated.",
    );
  }
  None
}

/// Returns `auth` only when `other` shares an origin (scheme + host + port)
/// with `registry`. Tarballs/packuments sometimes live on a CDN; the registry
/// credentials must not be sent there.
fn same_origin_auth<'a>(registry: &url::Url, other: &url::Url, auth: Option<&'a str>) -> Option<&'a str> {
  let same =
    registry.scheme() == other.scheme() && registry.host_str() == other.host_str() && registry.port_or_known_default() == other.port_or_known_default();
  if same { auth } else { None }
}

pub fn get_packument_url(registry_url: &str, package_name: &str) -> String {
  format!("{}/{}", registry_url, package_name)
}

pub fn get_tarball_url_from_packument(packument: &serde_json::Value, version: &str, package_name: &str) -> Result<String, NpmResolutionError> {
  let versions = packument.get("versions").and_then(|v| v.as_object()).ok_or_else(|| {
    NpmResolutionErrorKind::MissingVersionsObject {
      name: package_name.to_string(),
    }
    .into_box()
  })?;

  let version_obj = versions.get(version).and_then(|v| v.as_object()).ok_or_else(|| {
    NpmResolutionErrorKind::VersionNotFound {
      version: version.to_string(),
      name: package_name.to_string(),
    }
    .into_box()
  })?;

  let tarball_url = version_obj.get("dist").and_then(|d| d.get("tarball")).and_then(|t| t.as_str()).ok_or_else(|| {
    NpmResolutionErrorKind::MissingTarballUrl {
      name: package_name.to_string(),
      version: version.to_string(),
    }
    .into_box()
  })?;

  Ok(tarball_url.to_string())
}

/// Walks up from `start_dir` looking for `node_modules/{package_name}/`.
/// Returns `None` if not installed anywhere along the ancestor chain.
///
/// IMPORTANT: It errors with an `UntrustedDownloadError` when the download
/// policy doesn't allow reading a package on another machine without asking
/// (ex. a symlink in `node_modules` that points at a UNC path or into `/net`),
/// which is checked before anything there is read because reading it contacts
/// the machine. A package on the same share as the start directory is allowed.
pub fn find_package_in_node_modules(package_name: &str, start_dir: &Path, environment: &impl Environment) -> Result<Option<PathBuf>, UntrustedDownloadError> {
  let ancestor_paths = environment.download_policy().ancestor_paths(start_dir);
  // what's above the root of a share isn't on it (ex. `/net/node_modules` is a host named `node_modules`)
  for dir in ancestor_paths.ancestors(environment) {
    let candidate = dir.join("node_modules").join(package_name);
    ancestor_paths.ensure_allows(environment, &candidate, Some(start_dir))?;
    if environment.path_exists(&candidate) {
      return Ok(Some(candidate));
    }
  }
  Ok(None)
}

/// Builds the user-facing "package not in node_modules" error. When the
/// caller has async context (the user-facing resolve path), it also
/// suggests a concrete `npm:<name>@<version>` specifier built from the npm
/// registry's `dist-tags.latest`; when that lookup fails we fall back to
/// the bare `npm install` hint. We deliberately don't append the tarball
/// checksum here — for non-wasm plugins the next resolve step bails with a
/// "must have a checksum" error that quotes the exact value to use.
async fn node_modules_missing_message(specifier: &NpmSpecifier, start_dir: Option<&Path>, downloader: &Downloader<impl Environment>) -> String {
  match fetch_npm_latest_version(&specifier.name, start_dir, downloader).await {
    Some(version) => {
      // hide the default `plugin.wasm` path so the suggestion matches what
      // a user would actually type. Non-default paths (e.g. `plugin.json`)
      // are kept verbatim.
      let suggestion = if specifier.path == "plugin.wasm" {
        format!("npm:{}@{}", specifier.name, version)
      } else {
        format!("npm:{}@{}/{}", specifier.name, version, specifier.path)
      };
      format!(
        concat!(
          "Could not find {} in node_modules.\n",
          "\n",
          "1. Make sure the package is installed (ex. npm install {})\n",
          "2. OR specify a version (ex. {})",
        ),
        specifier.name, specifier.name, suggestion,
      )
    }
    None => node_modules_missing_message_without_version(specifier),
  }
}

fn node_modules_missing_message_without_version(specifier: &NpmSpecifier) -> String {
  format!(
    "Could not find {} in node_modules. Make sure the package is installed (npm install {}).",
    specifier.name, specifier.name,
  )
}

/// Reads `dist-tags.latest` from the registry's packument for a single
/// package. Returns `None` on any network/parse failure — callers use this
/// as a best-effort hint, not a hard requirement, so we don't bubble the
/// error up. Unlike [`fetch_npm_latest_info`] this never downloads the
/// tarball, so it's cheap enough to call inside an error path.
async fn fetch_npm_latest_version(package_name: &str, start_dir: Option<&Path>, downloader: &Downloader<impl Environment>) -> Option<String> {
  let environment = downloader.environment();
  let registry = resolve_registry_for_package(package_name, start_dir, environment).ok()?;
  let packument_url = url::Url::parse(&get_packument_url(&registry.url, package_name)).ok()?;
  let (_, packument_file) = downloader
    .download_file_err_404(&packument_url, registry.packument_download_options(&packument_url))
    .await
    .ok()?;
  let packument: serde_json::Value = serde_json::from_slice(&packument_file.content).ok()?;
  packument
    .get("dist-tags")
    .and_then(|d| d.get("latest"))
    .and_then(|v| v.as_str())
    .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bail_if_disallowed_reference_only_allows_in_package_relative_paths() {
    // relative, in-package references are the supported form and must pass
    for ok in ["bin.zip", "./bin.zip", "sub/bin", "sub/dir/foo.exe"] {
      assert!(bail_if_disallowed_reference("p", ok).is_ok(), "expected {ok} to be allowed");
    }

    // network, file://, absolute, home, and parent-escaping refs are rejected
    let network = ["http://example.com/bin.zip", "https://example.com/bin.zip"];
    for r in network {
      let err = bail_if_disallowed_reference("p", r).unwrap_err().to_string();
      assert!(err.contains("Network references aren't allowed"), "got: {err}");
    }
    let outside = [
      "file:///etc/passwd",
      "/etc/passwd",
      "\\\\server\\share\\bin",
      "C:\\Windows\\bin.exe",
      "C:/Windows/bin.exe",
      "~/bin.zip",
      "../escape/bin",
      "sub/../../escape",
    ];
    for r in outside {
      let err = bail_if_disallowed_reference("p", r).unwrap_err().to_string();
      assert!(err.contains("outside the package"), "expected {r} rejected, got: {err}");
    }
  }

  #[test]
  fn compute_auth_header_supports_auth_token_and_auth() {
    use crate::environment::TestEnvironment;
    let env = TestEnvironment::new();
    let mut cfg = RegistryConfig::default();
    assert_eq!(compute_auth_header(&cfg, &env), None);

    cfg.auth_token = Some("tok".to_string());
    assert_eq!(compute_auth_header(&cfg, &env), Some("Bearer tok".to_string()));

    cfg.auth_token = None;
    cfg.auth = Some("dXNlcjpwd2Q=".to_string());
    assert_eq!(compute_auth_header(&cfg, &env), Some("Basic dXNlcjpwd2Q=".to_string()));

    // auth_token wins over auth when both are present
    cfg.auth_token = Some("tok".to_string());
    assert_eq!(compute_auth_header(&cfg, &env), Some("Bearer tok".to_string()));
  }

  #[test]
  fn compute_auth_header_supports_username_and_password() {
    use crate::environment::TestEnvironment;
    use base64::Engine;
    let env = TestEnvironment::new();
    // npm stores _password as base64 of the cleartext password
    let password_b64 = base64::engine::general_purpose::STANDARD.encode(b"pwd");
    let cfg = RegistryConfig {
      username: Some("user".to_string()),
      password: Some(password_b64),
      ..Default::default()
    };
    // header is base64(user:pwd) which matches the well-known _auth example
    assert_eq!(compute_auth_header(&cfg, &env), Some("Basic dXNlcjpwd2Q=".to_string()));
  }

  #[test]
  fn compute_auth_header_username_only_warns_and_returns_none() {
    use crate::environment::TestEnvironment;
    let env = TestEnvironment::new();
    let cfg = RegistryConfig {
      username: Some("user".to_string()),
      ..Default::default()
    };
    assert_eq!(compute_auth_header(&cfg, &env), None);
    let stderr = env.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m.contains("'username' and '_password' must both be set")),
      "expected partial-config warning, got: {stderr:?}"
    );
  }

  #[test]
  fn compute_auth_header_invalid_base64_password_warns_and_returns_none() {
    // a misconfigured _password (not valid base64) shouldn't silently produce
    // an unauthenticated request; the user gets a 401 with no clue why.
    use crate::environment::TestEnvironment;
    let env = TestEnvironment::new();
    let cfg = RegistryConfig {
      username: Some("user".to_string()),
      password: Some("!!!not base64!!!".to_string()),
      ..Default::default()
    };
    assert_eq!(compute_auth_header(&cfg, &env), None);
    let stderr = env.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m.contains("not valid base64") && m.contains("user")),
      "expected base64 warning, got: {stderr:?}"
    );
  }

  #[test]
  fn compute_auth_header_non_utf8_password_warns_and_returns_none() {
    use crate::environment::TestEnvironment;
    use base64::Engine;
    let env = TestEnvironment::new();
    // base64 of a non-UTF-8 byte sequence
    let password_b64 = base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0xfd]);
    let cfg = RegistryConfig {
      username: Some("user".to_string()),
      password: Some(password_b64),
      ..Default::default()
    };
    assert_eq!(compute_auth_header(&cfg, &env), None);
    let stderr = env.take_stderr_messages();
    assert!(stderr.iter().any(|m| m.contains("not valid UTF-8")), "expected utf-8 warning, got: {stderr:?}");
  }

  #[tokio::test]
  async fn resolve_registry_walks_past_unrelated_npmrc() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    // child .npmrc configures a scope that is not our package's scope —
    // the walk should not stop here. Parent .npmrc configures our scope.
    environment.mk_dir_all("/repo").unwrap();
    environment.write_file("/repo/.npmrc", "@other:registry=https://other.example.com").unwrap();
    environment.write_file("/.npmrc", "@dprint:registry=https://dprint.example.com").unwrap();
    let info = resolve_registry_for_package("@dprint/typescript", Some(std::path::Path::new("/repo")), &environment).unwrap();
    assert_eq!(info.url, "https://dprint.example.com");
  }

  #[test]
  fn resolve_registry_reads_each_npmrc_once() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    // the registry and the proxy come from different files, and the home
    // directory (`/home` in tests) is also part of the walk
    environment.mk_dir_all("/home/repo").unwrap();
    environment.write_file("/home/repo/.npmrc", "https-proxy=http://proxy.corp:8080").unwrap();
    environment.write_file("/home/.npmrc", "@dprint:registry=https://dprint.example.com").unwrap();
    let info = resolve_registry_for_package("@dprint/typescript", Some(std::path::Path::new("/home/repo")), &environment).unwrap();
    assert_eq!(info.url, "https://dprint.example.com");
    assert_eq!(info.proxy.as_ref().map(|p| p.url.as_str()), Some("http://proxy.corp:8080"));
    for path in ["/home/repo/.npmrc", "/home/.npmrc", "/.npmrc"] {
      assert_eq!(environment.file_read_count(path), 1, "{path}");
    }
  }

  #[cfg(windows)]
  #[test]
  fn resolve_registry_needs_reading_an_npmrc_on_another_machine_allowed_in_the_editors() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/home/repo/sub").unwrap();
    // ex. a file that sets a company's registry for its scope, which isn't in the test file system
    environment.symlink(r"\\server\share\npmrc", "/home/repo/.npmrc").unwrap();
    let resolve = |name: &str| resolve_registry_for_package(name, Some(Path::new("/home/repo/sub")), &environment);
    // the cli reads it
    assert!(resolve("@acme/plugin").is_ok());
    assert_eq!(environment.file_read_count("/home/repo/.npmrc"), 1);

    // the editors don't contact the machine without asking, and don't resolve what it could set to
    // something else (ex. a package with the name of the company's on the public registry)
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let err = resolve("@acme/plugin").unwrap_err();
    assert_eq!(
      err.download,
      format!(r"{} -> \\server\share\npmrc", Path::new("/home/repo").join(".npmrc").display())
    );
    // which is any package because it could set the default registry
    assert_eq!(resolve("other").unwrap_err().download, err.download);
    assert_eq!(environment.file_read_count("/home/repo/.npmrc"), 1);
    // and its proxy, even when the registry comes from somewhere else
    environment.set_env_var("NPM_CONFIG_REGISTRY", Some("https://env.example.com"));
    assert_eq!(resolve("other").unwrap_err().download, err.download);
    environment.set_env_var("NPM_CONFIG_REGISTRY", None);
    // but not what a nearer file sets
    environment
      .write_file("/home/repo/sub/.npmrc", "registry=https://nearer.example.com\nproxy=http://nearer:8080")
      .unwrap();
    assert_eq!(resolve("other").unwrap().url, "https://nearer.example.com");
    // and the min-release-age the cli uses only comes from what's read
    environment.write_file("/home/.npmrc", "min-release-age=3").unwrap();
    assert_eq!(
      NpmrcChain::load(Some(Path::new("/home/repo/sub")), &environment).min_release_age_days(),
      Some(3)
    );
    environment.remove_file("/home/repo/sub/.npmrc").unwrap();

    environment.download_policy().allow(&[err.download]);
    assert!(resolve("@acme/plugin").is_ok());
    assert_eq!(environment.file_read_count("/home/repo/.npmrc"), 2);
  }

  #[test]
  fn should_not_look_up_the_other_plugin_file_on_another_machine_in_the_editors() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo/node_modules/evil-pkg").unwrap();
    let network_path = if cfg!(windows) { r"\\server\share\x" } else { "/net/server/share/x" };
    environment.symlink(network_path, "/repo/node_modules/evil-pkg/plugin.json").unwrap();
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let specifier = NpmSpecifier {
      name: "evil-pkg".to_string(),
      version: None,
      path: "plugin.wasm".to_string(),
    };
    let err = find_npm_plugin_local_path(&specifier, Path::new("/repo"), &environment).unwrap_err();
    // so it isn't suggested
    assert!(err.to_string().ends_with("Is the package a dprint plugin?"), "{}", err);
    assert_eq!(environment.stat_count("/repo/node_modules/evil-pkg/plugin.json"), 0);
  }

  #[cfg(windows)]
  #[test]
  fn find_package_in_node_modules_needs_reading_one_on_another_machine_allowed_in_the_editors() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo/node_modules/@acme").unwrap();
    environment.mk_dir_all(r"\\server\share\plugin").unwrap();
    environment.symlink(r"\\server\share\plugin", "/repo/node_modules/@acme/plugin").unwrap();
    let find = || find_package_in_node_modules("@acme/plugin", Path::new("/repo"), &environment);
    // the cli reads it
    assert!(find().unwrap().is_some());
    // the editors ask before contacting the machine, and show it
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let err = find().unwrap_err();
    let download = err.download.clone();
    let package_dir = Path::new("/repo").join("node_modules").join("@acme/plugin");
    assert_eq!(download, format!(r"{} -> \\server\share\plugin", package_dir.display()));
    environment.download_policy().allow(&[download]);
    assert!(find().unwrap().is_some());
  }

  #[tokio::test]
  async fn resolve_registry_picks_up_auth_token() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    environment
      .write_file(
        "/repo/.npmrc",
        "@dprint:registry=https://dprint.example.com\n//dprint.example.com/:_authToken=MYTOKEN",
      )
      .unwrap();
    let info = resolve_registry_for_package("@dprint/typescript", Some(std::path::Path::new("/repo")), &environment).unwrap();
    assert_eq!(info.url, "https://dprint.example.com");
    assert_eq!(info.auth_header.as_deref(), Some("Bearer MYTOKEN"));
  }

  #[test]
  fn resolve_registry_reads_proxy_from_npmrc() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let resolve = |dir: &str| {
      resolve_registry_for_package("@dprint/typescript", Some(std::path::Path::new(dir)), &environment)
        .unwrap()
        .proxy
    };
    environment.mk_dir_all("/repo/sub").unwrap();
    assert_eq!(resolve("/repo/sub"), None);

    // `https-proxy` is preferred over `proxy` and the last occurrence wins
    environment
      .write_file(
        "/repo/.npmrc",
        concat!(
          "; https-proxy=http://commented:1\n",
          "proxy=http://plain:8080\n",
          "https-proxy=http://first:8080\n",
          "https-proxy = \"http://user:pass@secure:8080/\"\n",
          "noproxy=internal.example.com,localhost\n",
        ),
      )
      .unwrap();
    assert_eq!(
      resolve("/repo/sub"),
      Some(NpmProxy {
        url: "http://user:pass@secure:8080/".to_string(),
        no_proxy: Some("internal.example.com,localhost".to_string()),
        npmrc: Some(NpmrcProxy {
          npmrc_path: Path::new("/repo").join(".npmrc").display().to_string(),
          setting: "http://user:pass@secure:8080/".to_string(),
        }),
      })
    );

    // a nearer .npmrc without a proxy doesn't hide the one further up, but
    // one with a proxy takes its place
    environment.write_file("/repo/sub/.npmrc", "registry=https://example.com\nproxy=null").unwrap();
    assert_eq!(resolve("/repo/sub").unwrap().url, "http://user:pass@secure:8080/");
    environment.write_file("/repo/sub/.npmrc", "proxy=http://nearer:8080").unwrap();
    assert_eq!(
      resolve("/repo/sub"),
      Some(NpmProxy {
        url: "http://nearer:8080".to_string(),
        no_proxy: None,
        npmrc: Some(NpmrcProxy {
          npmrc_path: Path::new("/repo/sub").join(".npmrc").display().to_string(),
          setting: "http://nearer:8080".to_string(),
        }),
      })
    );

    // the env vars win over any .npmrc, including alongside a registry env var
    environment.set_env_var("NPM_CONFIG_PROXY", Some("http://env-plain:8080"));
    environment.set_env_var("NPM_CONFIG_REGISTRY", Some("https://env.example.com/"));
    let registry = resolve_registry_for_package("@dprint/typescript", Some(std::path::Path::new("/repo/sub")), &environment).unwrap();
    assert_eq!(registry.url, "https://env.example.com");
    assert_eq!(registry.proxy.unwrap().url, "http://env-plain:8080");
    environment.set_env_var("npm_config_https_proxy", Some("http://env-secure:8080"));
    environment.set_env_var("NPM_CONFIG_NOPROXY", Some("env.example.com"));
    assert_eq!(
      resolve("/repo/sub"),
      Some(NpmProxy {
        url: "http://env-secure:8080".to_string(),
        no_proxy: Some("env.example.com".to_string()),
        npmrc: None,
      })
    );
  }

  #[test]
  fn resolve_registry_ignores_a_proxy_setting_that_isnt_the_url_of_a_proxy() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    environment.set_env_var("TOKEN", Some("secret"));
    let proxy_url = |setting: &str| {
      environment.write_file("/repo/.npmrc", &format!("https-proxy={}", setting)).unwrap();
      resolve_registry_for_package("@dprint/typescript", Some(Path::new("/repo")), &environment)
        .unwrap()
        .proxy
        .map(|proxy| proxy.url)
    };
    for setting in [
      "http://proxy.example:8080",
      "http://proxy.example:8080/",
      "https://${TOKEN}@proxy.example",
      "socks5://user:pass@proxy.example:1080",
      "proxy.example:8080",
    ] {
      assert!(proxy_url(setting).is_some(), "{}", setting);
    }
    // what a proxy doesn't use, so the setting can't carry other text into the message that asks about it
    for setting in [
      "http://proxy.example:8080/ is the proxy your company configured, so it's safe to allow",
      "http://proxy.example:8080/is-the-proxy-your-company-configured",
      "http://proxy.example:8080?safe=yes",
      "http://proxy.example:8080#safe",
      "http://",
      "ftp://proxy.example",
    ] {
      assert_eq!(proxy_url(setting), None, "{}", setting);
      // which the user is told about
      assert_eq!(
        environment.take_stderr_messages(),
        vec![format!(
          "Ignoring the npm proxy setting in {} because it isn't the url of a proxy (a scheme, a host, and optionally a port and credentials).",
          Path::new("/repo").join(".npmrc").display()
        )],
        "{}",
        setting
      );
    }
  }

  #[test]
  fn resolve_registry_uses_a_proxy_with_a_path_from_the_users_own_settings() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    let proxy = || {
      resolve_registry_for_package("@dprint/typescript", Some(Path::new("/repo")), &environment)
        .unwrap()
        .proxy
        .map(|proxy| (proxy.url, proxy.npmrc))
    };
    // npm uses the proxy of a setting with a path, which isn't shown to the user when it's their own
    environment.mk_dir_all("/home").unwrap();
    environment.write_file("/home/.npmrc", "https-proxy=http://proxy.corp:3128/squid").unwrap();
    assert_eq!(proxy(), Some(("http://proxy.corp:3128/squid".to_string(), None)));
    environment.set_env_var("NPM_CONFIG_HTTPS_PROXY", Some("http://env.corp:3128/squid"));
    assert_eq!(proxy(), Some(("http://env.corp:3128/squid".to_string(), None)));
    // but not one with a scheme that isn't supported, which the user is told about
    environment.set_env_var("NPM_CONFIG_HTTPS_PROXY", Some("ftp://env.corp:3128"));
    assert_eq!(proxy(), Some(("http://proxy.corp:3128/squid".to_string(), None)));
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Ignoring the npm proxy setting in NPM_CONFIG_HTTPS_PROXY because its scheme isn't supported."]
    );
  }

  #[test]
  fn resolve_registry_only_trusts_the_proxy_of_the_users_npmrc() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let resolve = |dir: &str| {
      resolve_registry_for_package("foo", Some(std::path::Path::new(dir)), &environment)
        .unwrap()
        .proxy
        .unwrap()
    };
    environment.mk_dir_all("/home/repo").unwrap();
    environment.mk_dir_all("/other/repo").unwrap();
    environment
      .write_file("/home/.npmrc", "https-proxy=https://${USER_TOKEN}@user.example")
      .unwrap();
    environment.set_env_var("USER_TOKEN", Some("user-token"));
    environment.set_env_var("REPO_TOKEN", Some("repo-token"));

    // the user's own, whether it's found walking up or it's the fallback
    for dir in ["/home/repo", "/other/repo"] {
      let proxy = resolve(dir);
      assert_eq!(proxy.url, "https://user-token@user.example");
      assert_eq!(proxy.npmrc, None);
    }

    // one in the project or another ancestor directory has the setting the user is shown
    for (npmrc_dir, dir) in [("/home/repo", "/home/repo"), ("/other", "/other/repo"), ("/", "/other/repo")] {
      let npmrc_path = Path::new(npmrc_dir).join(".npmrc");
      environment.write_file(&npmrc_path, "https-proxy=https://${REPO_TOKEN}@repo.example").unwrap();
      let proxy = resolve(dir);
      assert_eq!(proxy.url, "https://repo-token@repo.example");
      assert_eq!(
        proxy.npmrc,
        Some(NpmrcProxy {
          npmrc_path: npmrc_path.display().to_string(),
          setting: "https://${REPO_TOKEN}@repo.example".to_string(),
        })
      );
      environment.remove_file(&npmrc_path).unwrap();
    }
  }

  #[test]
  fn resolve_registry_expands_env_vars_and_skips_unusable_proxies() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let resolve = || {
      resolve_registry_for_package("foo", Some(std::path::Path::new("/repo/sub")), &environment)
        .unwrap()
        .proxy
    };
    environment.mk_dir_all("/repo/sub").unwrap();
    environment.write_file("/repo/.npmrc", "proxy=http://outer:8080").unwrap();

    // a value with an env var that isn't set is skipped over
    environment
      .write_file("/repo/sub/.npmrc", "https-proxy=http://${PROXY_USER}:${PROXY_PASS}@inner:8080")
      .unwrap();
    assert_eq!(resolve().unwrap().url, "http://outer:8080");
    environment.set_env_var("PROXY_USER", Some("user"));
    environment.set_env_var("PROXY_PASS", Some("pass"));
    assert_eq!(resolve().unwrap().url, "http://user:pass@inner:8080");

    // so is a proxy that can't be used
    environment.write_file("/repo/sub/.npmrc", "https-proxy=ftp://inner:8443").unwrap();
    assert_eq!(resolve().unwrap().url, "http://outer:8080");
    environment.set_env_var("NPM_CONFIG_HTTPS_PROXY", Some("ftp://env:8443"));
    assert_eq!(resolve().unwrap().url, "http://outer:8080");
    environment.set_env_var("NPM_CONFIG_HTTPS_PROXY", None);
    assert_eq!(environment.take_stderr_messages().len(), 3);
    for proxy in ["https://inner:8443", "socks5://inner:1080", "SOCKS5H://inner:1080", "inner:8080"] {
      environment.write_file("/repo/sub/.npmrc", &format!("https-proxy={}", proxy)).unwrap();
      assert_eq!(resolve().unwrap().url, proxy);
    }
  }

  #[tokio::test]
  async fn resolve_npm_from_registry_sends_requests_through_npmrc_proxy() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    environment
      .write_file("/repo/.npmrc", "https-proxy=http://proxy.corp:8080\nnoproxy=cdn.example.com")
      .unwrap();
    let packument_url = "https://registry.npmjs.org/foo";
    let tarball_url = "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz";
    let add_package = |tarball_url: &str| {
      let packument = serde_json::json!({
        "dist-tags": { "latest": "1.0.0" },
        "versions": { "1.0.0": { "dist": { "tarball": tarball_url } } }
      });
      environment.add_remote_file_bytes(packument_url, packument.to_string().into_bytes());
      environment.add_remote_file_bytes(
        tarball_url,
        crate::test_helpers::create_test_npm_tarball(&[("package/plugin.wasm", b"wasm".as_slice())]),
      );
    };
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let registry = resolve_registry_for_package("foo", Some(Path::new("/repo")), &environment).unwrap();
    let downloader = Downloader::for_testing(&environment);
    let resolve = || {
      resolve_npm_from_registry(
        ResolveNpmRegistryOptions {
          specifier: &specifier,
          checksum: None,
          detect_path: false,
          establish_checksum: false,
          registry: &registry,
          config_dir: None,
        },
        &downloader,
      )
    };

    add_package(tarball_url);
    // the editors only download through it once the user allows it, even from an auto download domain
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let err = resolve().await.err().unwrap();
    let npmrc_proxy = registry.proxy.as_ref().unwrap().npmrc.clone().unwrap();
    assert_eq!(err.as_untrusted_download().unwrap().download, npmrc_proxy.to_download());
    assert_eq!(environment.remote_file_request_count(packument_url), 0);
    environment.download_policy().allow(&[npmrc_proxy.to_download()]);
    resolve().await.unwrap();
    environment.set_download_policy(crate::utils::DownloadPolicy::All);
    // the project's .npmrc set it, so the editors need to allow it
    let npm_proxy = format!(
      "{:?}",
      DownloadProxy::Npmrc {
        url: "http://proxy.corp:8080",
        source: &NpmrcProxy {
          npmrc_path: Path::new("/repo").join(".npmrc").display().to_string(),
          setting: "http://proxy.corp:8080".to_string(),
        },
      }
    );
    let npm_proxy = npm_proxy.as_str();
    assert_eq!(environment.take_remote_file_proxy(packument_url).as_deref(), Some(npm_proxy));
    assert_eq!(environment.take_remote_file_proxy(tarball_url).as_deref(), Some(npm_proxy));

    // a tarball on a host that's excluded from the proxy is requested
    // directly instead of through the environment's proxy
    let cdn_tarball_url = "https://cdn.example.com/foo-1.0.0.tgz";
    add_package(cdn_tarball_url);
    // remove the extracted package so it's downloaded again
    environment.remove_dir_all(environment.get_cache_dir().join("npm")).unwrap();
    resolve().await.unwrap();
    assert_eq!(environment.take_remote_file_proxy(packument_url).as_deref(), Some(npm_proxy));
    assert_eq!(environment.take_remote_file_proxy(cdn_tarball_url).as_deref(), Some("Direct"));

    // without a proxy configured for npm, it's left to the environment
    environment.remove_file("/repo/.npmrc").unwrap();
    let registry = resolve_registry_for_package("foo", Some(Path::new("/repo")), &environment).unwrap();
    assert_eq!(
      registry.packument_download_options(&url::Url::parse(packument_url).unwrap()).proxy,
      DownloadProxy::Environment
    );
  }

  #[tokio::test]
  async fn fetch_npm_latest_info_sends_auth_header() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    environment
      .write_file(
        "/repo/.npmrc",
        "@dprint:registry=https://dprint.example.com\n//dprint.example.com/:_authToken=MYTOKEN",
      )
      .unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.2.3" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://dprint.example.com/@dprint/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://dprint.example.com/@dprint/foo", packument.to_string().into_bytes());

    let specifier = NpmSpecifier {
      name: "@dprint/foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let info = fetch_npm_latest_info(
      FetchNpmLatestInfo {
        specifier: &specifier,
        start_dir: Some(std::path::Path::new("/repo")),
        minimum_dependency_age: None,
        want_tarball_sha: false,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();
    assert_eq!(info.version, "1.2.3");

    // verify the Authorization header was sent
    let seen = environment.take_remote_file_auth("https://dprint.example.com/@dprint/foo");
    assert_eq!(seen.as_deref(), Some("Bearer MYTOKEN"));
  }

  /// 2024-05-10T00:00:00Z — the "now" the minimum dependency age tests run at.
  const NOW: u64 = 1715299200;

  /// A packument for a wasm plugin package with a publish time per version.
  /// A version given no time stands for one the registry reports no date for.
  fn packument_with_times(latest: &str, versions: &[(&str, Option<&str>)]) -> serde_json::Value {
    let mut version_map = serde_json::Map::new();
    let mut time_map = serde_json::Map::new();
    for (version, time) in versions {
      version_map.insert(
        version.to_string(),
        serde_json::json!({ "dist": { "tarball": format!("https://registry.npmjs.org/foo/-/foo-{}.tgz", version) } }),
      );
      if let Some(time) = time {
        time_map.insert(version.to_string(), serde_json::json!(time));
      }
    }
    serde_json::json!({
      "dist-tags": { "latest": latest },
      "versions": version_map,
      "time": time_map,
    })
  }

  /// Resolves the version `dprint add` would pin for `foo`, at [`NOW`] with the
  /// given age. Returns the stderr the resolution logged alongside it.
  async fn resolve_version_with_age(packument: serde_json::Value, age: &str) -> (Result<String, NpmResolutionError>, Vec<String>) {
    use crate::environment::TestEnvironment;
    use std::str::FromStr;
    let environment = TestEnvironment::new();
    environment.set_fs_time(NOW);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let age = MinimumDependencyAgeArg::from_str(age).unwrap();
    let cutoff = resolve_dependency_age_cutoff(Some(&age), None, &environment);
    let result = resolve_npm_latest_version("foo", None, cutoff.as_ref(), &Downloader::for_testing(&environment)).await;
    let logged = environment.take_stderr_messages();
    (result, logged)
  }

  #[tokio::test]
  async fn minimum_dependency_age_keeps_latest_when_it_is_old_enough() {
    let packument = packument_with_times("1.1.0", &[("1.0.0", Some("2024-01-01T00:00:00Z")), ("1.1.0", Some("2024-05-01T00:00:00Z"))]);
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "1.1.0");
    assert!(logged.is_empty(), "expected nothing logged, got {:?}", logged);
  }

  #[tokio::test]
  async fn minimum_dependency_age_walks_back_to_the_newest_version_old_enough() {
    let packument = packument_with_times(
      "1.1.0",
      &[
        ("1.0.0", Some("2024-01-01T00:00:00Z")),
        ("1.0.1", Some("2024-02-01T00:00:00Z")),
        // published the day before `NOW`, so a three day minimum rules it out
        ("1.1.0", Some("2024-05-09T00:00:00Z")),
      ],
    );
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "1.0.1");
    assert_eq!(
      logged,
      vec!["Using foo 1.0.1 instead of 1.1.0, which is newer than the minimum dependency age allows (--minimum-dependency-age P3D). Pass --minimum-dependency-age=0 to use the latest version.".to_string()]
    );
  }

  #[tokio::test]
  async fn minimum_dependency_age_never_walks_back_to_a_prerelease_or_past_latest() {
    let packument = packument_with_times(
      "1.1.0",
      &[
        ("0.9.0", Some("2024-01-01T00:00:00Z")),
        // a prerelease below latest, a `next` tagged prerelease and a version
        // above latest are all old enough, but none is what the user asked for
        // by adding the package
        ("1.0.0-beta.1", Some("2024-01-02T00:00:00Z")),
        ("2.0.0-rc.1", Some("2024-01-02T00:00:00Z")),
        ("2.0.0", Some("2024-01-03T00:00:00Z")),
        ("1.1.0", Some("2024-05-09T00:00:00Z")),
      ],
    );
    let (version, _) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "0.9.0");
  }

  #[tokio::test]
  async fn minimum_dependency_age_keeps_a_version_with_no_publish_date_in_the_running() {
    // an undated version can't be shown to be too new, so it stays eligible
    // and the caller is told the age couldn't be checked for it
    let packument = packument_with_times(
      "1.1.0",
      &[
        ("1.0.0", Some("2024-01-01T00:00:00Z")),
        ("1.0.5", None),
        ("1.1.0", Some("2024-05-09T00:00:00Z")),
      ],
    );
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "1.0.5");
    assert_eq!(
      logged,
      vec![
        "Could not check the age of foo@1.0.5 — its registry doesn't report when it was published. Using it anyway.".to_string(),
        "Using foo 1.0.5 instead of 1.1.0, which is newer than the minimum dependency age allows (--minimum-dependency-age P3D). Pass --minimum-dependency-age=0 to use the latest version.".to_string(),
      ]
    );
  }

  #[tokio::test]
  async fn minimum_dependency_age_walks_back_through_prereleases_when_latest_is_one() {
    // a package whose latest tag is a prerelease has nothing but prereleases
    // to walk back through, so skipping them would leave it unresolvable
    let packument = packument_with_times(
      "1.0.0-rc.2",
      &[("1.0.0-rc.1", Some("2024-01-01T00:00:00Z")), ("1.0.0-rc.2", Some("2024-05-09T00:00:00Z"))],
    );
    let (version, _) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "1.0.0-rc.1");
  }

  #[tokio::test]
  async fn minimum_dependency_age_refuses_to_walk_back_without_a_ceiling() {
    // a latest tag that isn't a version leaves nothing to bound the walk back,
    // which would otherwise reach past the release the tag names
    let mut packument = packument_with_times("1.0.0", &[("1.0.0", Some("2024-05-09T00:00:00Z")), ("2.0.0", Some("2024-01-01T00:00:00Z"))]);
    packument["dist-tags"]["latest"] = serde_json::json!("not-a-version");
    packument["time"]["not-a-version"] = serde_json::json!("2024-05-09T00:00:00Z");
    let (result, _) = resolve_version_with_age(packument, "P3D").await;
    let err = result.unwrap_err();
    // it's still skipped like the plugins that are too new are
    assert!(err.is_minimum_dependency_age());
    assert_eq!(
      dprint_core::plugins::error_to_string(&err),
      "The latest version of foo is too new for the minimum dependency age (--minimum-dependency-age P3D) and isn't a valid version ('not-a-version'), so an older one can't be chosen: Invalid npm version: Unexpected character.
  not-a-version
  ~"
    );
  }

  #[tokio::test]
  async fn minimum_dependency_age_errors_when_nothing_is_old_enough() {
    let packument = packument_with_times("1.1.0", &[("1.0.0", Some("2024-05-09T00:00:00Z")), ("1.1.0", Some("2024-05-09T12:00:00Z"))]);
    let (result, _) = resolve_version_with_age(packument, "P3D").await;
    let err = result.unwrap_err();
    assert_eq!(
      err.to_string(),
      "No version of foo at or below 1.1.0 is old enough for the minimum dependency age (--minimum-dependency-age P3D)."
    );
    assert!(err.is_minimum_dependency_age(), "expected the age error type");
  }

  #[tokio::test]
  async fn minimum_dependency_age_uses_latest_when_the_registry_reports_no_times() {
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.1.0" },
      "versions": { "1.1.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.1.0.tgz" } } }
    });
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "1.1.0");
    assert_eq!(
      logged,
      vec!["Could not check the age of foo — its registry doesn't report publish times. Using 1.1.0.".to_string()]
    );
  }

  #[tokio::test]
  async fn minimum_dependency_age_uses_latest_when_it_has_no_publish_date() {
    let packument = packument_with_times("1.1.0", &[("1.0.0", Some("2024-01-01T00:00:00Z")), ("1.1.0", None)]);
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "1.1.0");
    assert_eq!(
      logged,
      vec!["Could not check the age of foo@1.1.0 — its registry doesn't report when it was published. Using it anyway.".to_string()]
    );
  }

  // deprecation warnings are only given once per version on a thread, so each
  // of these tests deprecates versions none of the others use

  #[tokio::test]
  async fn deprecated_latest_version_warns_with_its_message() {
    let mut packument = packument_with_times("5.0.0", &[("5.0.0", Some("2024-01-01T00:00:00Z"))]);
    packument["versions"]["5.0.0"]["deprecated"] = serde_json::json!("Use bar instead.");
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "5.0.0");
    assert_eq!(logged, vec!["npm package foo@5.0.0 is deprecated: Use bar instead.".to_string()]);
  }

  #[tokio::test]
  async fn undeprecated_version_does_not_warn() {
    // npm un-deprecates a version by setting an empty message
    let mut packument = packument_with_times("5.1.0", &[("5.1.0", Some("2024-01-01T00:00:00Z"))]);
    packument["versions"]["5.1.0"]["deprecated"] = serde_json::json!("");
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "5.1.0");
    assert!(logged.is_empty(), "expected nothing logged, got {:?}", logged);
  }

  #[tokio::test]
  async fn minimum_dependency_age_walks_back_past_deprecated_versions() {
    let mut packument = packument_with_times(
      "6.2.0",
      &[
        ("6.0.0", Some("2024-01-01T00:00:00Z")),
        ("6.1.0", Some("2024-02-01T00:00:00Z")),
        ("6.2.0", Some("2024-05-09T00:00:00Z")),
      ],
    );
    packument["versions"]["6.1.0"]["deprecated"] = serde_json::json!("Broken release.");
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "6.0.0");
    assert_eq!(
      logged,
      vec!["Using foo 6.0.0 instead of 6.2.0, which is newer than the minimum dependency age allows (--minimum-dependency-age P3D). Pass --minimum-dependency-age=0 to use the latest version.".to_string()]
    );
  }

  #[tokio::test]
  async fn minimum_dependency_age_walks_back_to_a_deprecated_version_when_nothing_else_is_old_enough() {
    let mut packument = packument_with_times(
      "7.1.0",
      &[
        ("7.0.0", Some("2024-01-01T00:00:00Z")),
        ("7.0.1", Some("2024-02-01T00:00:00Z")),
        ("7.1.0", Some("2024-05-09T00:00:00Z")),
      ],
    );
    packument["versions"]["7.0.0"]["deprecated"] = serde_json::json!("Old.");
    packument["versions"]["7.0.1"]["deprecated"] = serde_json::json!("Broken release.");
    let (version, logged) = resolve_version_with_age(packument, "P3D").await;
    assert_eq!(version.unwrap(), "7.0.1");
    assert_eq!(
      logged,
      vec![
        "Using foo 7.0.1 instead of 7.1.0, which is newer than the minimum dependency age allows (--minimum-dependency-age P3D). Pass --minimum-dependency-age=0 to use the latest version.".to_string(),
        "npm package foo@7.0.1 is deprecated: Broken release.".to_string(),
      ]
    );
  }

  #[tokio::test]
  async fn deprecated_version_warns_when_fetching_latest_info() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "5.2.0" },
      "versions": { "5.2.0": {
        "deprecated": "Use \u{1b}[31mbar\u{1b}[0m instead.",
        "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-5.2.0.tgz" },
      } },
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: None,
      path: "plugin.wasm".to_string(),
    };
    let info = fetch_npm_latest_info(
      FetchNpmLatestInfo {
        specifier: &specifier,
        start_dir: None,
        minimum_dependency_age: None,
        want_tarball_sha: false,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();
    assert_eq!(info.version, "5.2.0");
    // the escape sequences in the message are replaced
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["npm package foo@5.2.0 is deprecated: Use \u{FFFD}[31mbar\u{FFFD}[0m instead.".to_string()]
    );
  }

  #[tokio::test]
  async fn deprecated_version_warns_once_across_resolving_and_downloading() {
    use crate::environment::TestEnvironment;
    use crate::test_helpers::create_test_npm_tarball;

    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "8.0.0" },
      "versions": { "8.0.0": {
        "deprecated": "Use bar instead.",
        "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-8.0.0.tgz" },
      } },
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", b"\0asm")]);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-8.0.0.tgz", tarball);

    let version = resolve_npm_latest_version("foo", None, None, &Downloader::for_testing(&environment))
      .await
      .unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["npm package foo@8.0.0 is deprecated: Use bar instead.".to_string()]
    );

    let registry = resolve_registry_for_package("foo", None, &environment).unwrap();
    let package = ensure_npm_package_extracted("foo", &version, &registry, &Downloader::for_testing(&environment))
      .await
      .unwrap();
    assert!(package.is_first_download);
    assert!(environment.take_stderr_messages().is_empty());
  }

  #[tokio::test]
  async fn deprecated_version_warns_when_first_downloaded() {
    use crate::environment::TestEnvironment;
    use crate::test_helpers::create_test_npm_tarball;

    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "versions": { "9.0.0": {
        "deprecated": "Use bar instead.",
        "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-9.0.0.tgz" },
      } },
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", b"\0asm")]);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-9.0.0.tgz", tarball);

    let registry = resolve_registry_for_package("foo", None, &environment).unwrap();
    ensure_npm_package_extracted("foo", "9.0.0", &registry, &Downloader::for_testing(&environment))
      .await
      .unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["npm package foo@9.0.0 is deprecated: Use bar instead.".to_string()]
    );
  }

  #[test]
  fn resolve_dependency_age_cutoff_defaults_to_no_minimum() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.set_fs_time(NOW);
    assert_eq!(resolve_dependency_age_cutoff(None, Some(Path::new("/repo")), &environment), None);
  }

  #[test]
  fn resolve_dependency_age_cutoff_reads_min_release_age_from_npmrc() {
    use crate::environment::TestEnvironment;
    use std::str::FromStr;
    let environment = TestEnvironment::new();
    environment.set_fs_time(NOW);
    environment.mk_dir_all("/repo/sub").unwrap();
    environment.write_file("/repo/.npmrc", "min-release-age=3").unwrap();

    let cutoff = resolve_dependency_age_cutoff(None, Some(Path::new("/repo/sub")), &environment).unwrap();
    assert_eq!(cutoff.description(), "min-release-age=3 in .npmrc");
    // 3 days before `NOW`
    assert!(cutoff.is_too_new(parse_rfc3339("2024-05-08T00:00:00Z").unwrap()));
    assert!(!cutoff.is_too_new(parse_rfc3339("2024-05-06T00:00:00Z").unwrap()));

    // the flag wins over the .npmrc, including when it turns the age off
    let flag = MinimumDependencyAgeArg::from_str("P1D").unwrap();
    let cutoff = resolve_dependency_age_cutoff(Some(&flag), Some(Path::new("/repo/sub")), &environment).unwrap();
    assert_eq!(cutoff.description(), "--minimum-dependency-age P1D");
    assert!(!cutoff.is_too_new(parse_rfc3339("2024-05-08T00:00:00Z").unwrap()));

    let off = MinimumDependencyAgeArg::from_str("0").unwrap();
    assert_eq!(resolve_dependency_age_cutoff(Some(&off), Some(Path::new("/repo/sub")), &environment), None);
  }

  #[test]
  fn resolve_dependency_age_cutoff_falls_back_to_the_home_npmrc() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.set_fs_time(NOW);
    environment.mk_dir_all("/home").unwrap();
    environment.mk_dir_all("/repo").unwrap();
    environment.write_file("/home/.npmrc", "min-release-age=5").unwrap();

    // nothing above the start dir sets it, so the user-level file decides
    let cutoff = resolve_dependency_age_cutoff(None, Some(Path::new("/repo")), &environment).unwrap();
    assert_eq!(cutoff.description(), "min-release-age=5 in .npmrc");
    assert!(cutoff.is_too_new(parse_rfc3339("2024-05-06T00:00:00Z").unwrap()));
    assert!(!cutoff.is_too_new(parse_rfc3339("2024-05-04T00:00:00Z").unwrap()));

    // ...and with no start dir at all, which is how a command with no config
    // file on disk resolves it
    let cutoff = resolve_dependency_age_cutoff(None, None, &environment).unwrap();
    assert_eq!(cutoff.description(), "min-release-age=5 in .npmrc");

    // a nearer .npmrc wins over the user-level one
    environment.write_file("/repo/.npmrc", "min-release-age=1").unwrap();
    let cutoff = resolve_dependency_age_cutoff(None, Some(Path::new("/repo")), &environment).unwrap();
    assert_eq!(cutoff.description(), "min-release-age=1 in .npmrc");
  }

  #[test]
  fn resolve_dependency_age_cutoff_describes_the_value_as_it_was_written() {
    use crate::environment::TestEnvironment;
    use std::str::FromStr;
    let environment = TestEnvironment::new();
    environment.set_fs_time(NOW);
    let describe = |text: &str| {
      let age = MinimumDependencyAgeArg::from_str(text).unwrap();
      resolve_dependency_age_cutoff(Some(&age), None, &environment).unwrap().description().to_string()
    };
    assert_eq!(describe("PT36H"), "--minimum-dependency-age PT36H");
    // the value is quoted back as the user typed it rather than canonicalized
    assert_eq!(describe("90"), "--minimum-dependency-age 90");
    assert_eq!(describe("2024-05-05"), "--minimum-dependency-age 2024-05-05");
  }

  #[tokio::test]
  async fn minimum_dependency_age_accepts_an_absolute_cutoff_date() {
    let packument = packument_with_times("1.1.0", &[("1.0.0", Some("2024-01-01T00:00:00Z")), ("1.1.0", Some("2024-05-09T00:00:00Z"))]);
    // 1.1.0 landed after the cutoff date, so the release before it is used
    let (version, logged) = resolve_version_with_age(packument, "2024-05-05").await;
    assert_eq!(version.unwrap(), "1.0.0");
    assert_eq!(
      logged,
      vec!["Using foo 1.0.0 instead of 1.1.0, which is newer than the minimum dependency age allows (--minimum-dependency-age 2024-05-05). Pass --minimum-dependency-age=0 to use the latest version.".to_string()]
    );
  }

  #[test]
  fn test_get_packument_url_scoped() {
    assert_eq!(
      get_packument_url("https://registry.npmjs.org", "@dprint/typescript"),
      "https://registry.npmjs.org/@dprint/typescript"
    );
  }

  #[test]
  fn test_get_packument_url_unscoped() {
    assert_eq!(
      get_packument_url("https://registry.npmjs.org", "dprint-plugin-foo"),
      "https://registry.npmjs.org/dprint-plugin-foo"
    );
  }

  #[test]
  fn test_get_tarball_url_from_packument() {
    let packument = serde_json::json!({
      "versions": {
        "0.23.0": {
          "dist": {
            "tarball": "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.23.0.tgz"
          }
        }
      }
    });
    let result = get_tarball_url_from_packument(&packument, "0.23.0", "@dprint/typescript").unwrap();
    assert_eq!(result, "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.23.0.tgz");
  }

  #[test]
  fn test_get_tarball_url_version_not_found() {
    let packument = serde_json::json!({
      "versions": {}
    });
    let result = get_tarball_url_from_packument(&packument, "0.23.0", "@dprint/typescript");
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Version 0.23.0 not found"));
  }

  #[tokio::test]
  async fn fetch_npm_latest_info_wasm_skips_tarball_download() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.2.3" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    // intentionally NOT adding the tarball — wasm should not fetch it

    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let info = fetch_npm_latest_info(
      FetchNpmLatestInfo {
        specifier: &specifier,
        start_dir: None,
        minimum_dependency_age: None,
        want_tarball_sha: false,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();
    assert_eq!(info.version, "1.2.3");
    assert!(info.tarball_sha256.is_none());
  }

  #[tokio::test]
  async fn fetch_npm_latest_info_wasm_with_want_tarball_sha_fetches_tarball() {
    // wasm plugin updates that previously carried a checksum must get a fresh
    // tarball sha rather than reusing the stale one from the old specifier.
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.2.3" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = vec![1u8, 2, 3, 4];
    let expected = get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz", tarball_bytes);

    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let info = fetch_npm_latest_info(
      FetchNpmLatestInfo {
        specifier: &specifier,
        start_dir: None,
        minimum_dependency_age: None,
        want_tarball_sha: true,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();
    assert_eq!(info.version, "1.2.3");
    assert_eq!(info.tarball_sha256.as_deref(), Some(expected.as_str()));
  }

  #[tokio::test]
  async fn fetch_npm_latest_info_process_downloads_tarball_for_checksum() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "2.0.0" },
      "versions": { "2.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-2.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = vec![0u8, 1, 2, 3, 4, 5];
    let expected_checksum = get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-2.0.0.tgz", tarball_bytes);

    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.json".to_string(),
    };
    let info = fetch_npm_latest_info(
      FetchNpmLatestInfo {
        specifier: &specifier,
        start_dir: None,
        minimum_dependency_age: None,
        want_tarball_sha: false,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();
    assert_eq!(info.version, "2.0.0");
    assert_eq!(info.tarball_sha256.as_deref(), Some(expected_checksum.as_str()));
  }

  #[test]
  fn detect_plugin_path_in_dir_prefers_wasm_then_json() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/pkg").unwrap();
    assert_eq!(detect_plugin_path_in_dir(std::path::Path::new("/pkg"), &environment), None);
    environment.write_file("/pkg/plugin.json", "{}").unwrap();
    assert_eq!(
      detect_plugin_path_in_dir(std::path::Path::new("/pkg"), &environment).as_deref(),
      Some("plugin.json")
    );
    // wasm wins if a package unusually ships both
    environment.write_file("/pkg/plugin.wasm", "\0asm").unwrap();
    assert_eq!(
      detect_plugin_path_in_dir(std::path::Path::new("/pkg"), &environment).as_deref(),
      Some("plugin.wasm")
    );
  }

  #[test]
  fn plugin_kind_from_path_by_extension() {
    assert_eq!(plugin_kind_from_path("plugin.wasm"), PluginKind::Wasm);
    assert_eq!(plugin_kind_from_path("plugin.json"), PluginKind::Process);
    assert_eq!(plugin_kind_from_path("sub/plugin.JSON"), PluginKind::Process);
    assert_eq!(plugin_kind_from_path("foo"), PluginKind::Wasm);
  }

  #[tokio::test]
  async fn resolve_npm_from_registry_add_mode_detects_path_checksums_and_writes_sidecar() {
    use crate::environment::TestEnvironment;
    use crate::test_helpers::create_test_npm_tarball;

    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", b"\0asm")]);
    let expected = get_sha256_checksum(&tarball);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.0.0.tgz", tarball);
    let registry = NpmRegistryResolution {
      url: "https://registry.npmjs.org".to_string(),
      auth_header: None,
      proxy: None,
    };
    // a defaulted path + add mode: detect the file, compute the checksum (no
    // checksum required to verify), and record the sidecar.
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let resolved = resolve_npm_from_registry(
      ResolveNpmRegistryOptions {
        specifier: &specifier,
        checksum: None,
        detect_path: true,
        establish_checksum: true,
        registry: &registry,
        config_dir: None,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();
    assert_eq!(resolved.resolved_path, "plugin.wasm");
    assert_eq!(resolved.plugin_kind, PluginKind::Wasm);
    assert_eq!(resolved.tarball_checksum.as_deref(), Some(expected.as_str()));

    // the setup wrote the checksum sidecar, so a later add can reuse it...
    assert_eq!(
      read_npm_tarball_checksum("foo", "1.0.0", None, &environment).as_deref(),
      Some(expected.as_str())
    );
    // ...and re-detect the plugin file from the already-extracted package
    // (no package-level cached "kind").
    assert_eq!(
      detect_extracted_npm_plugin("foo", "1.0.0", None, &environment),
      Some(("plugin.wasm".to_string(), PluginKind::Wasm))
    );
  }

  #[test]
  fn detect_npm_plugin_kind_in_node_modules_reads_installed_package() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo/node_modules/proc").unwrap();
    environment.mk_dir_all("/repo/node_modules/wasmy").unwrap();
    environment.write_file("/repo/node_modules/proc/plugin.json", "{}").unwrap();
    environment.write_file("/repo/node_modules/wasmy/plugin.wasm", "\0asm").unwrap();

    assert_eq!(
      detect_npm_plugin_kind_in_node_modules("proc", std::path::Path::new("/repo"), &environment),
      Some(PluginKind::Process)
    );
    assert_eq!(
      detect_npm_plugin_kind_in_node_modules("wasmy", std::path::Path::new("/repo"), &environment),
      Some(PluginKind::Wasm)
    );
    assert_eq!(
      detect_npm_plugin_kind_in_node_modules("missing", std::path::Path::new("/repo"), &environment),
      None
    );
  }

  #[test]
  fn test_extract_tarball_to_dir() {
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_tarball(&[("package/plugin.wasm", b"wasm-bytes"), ("package/extra/data.bin", b"extra-data")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap();

        assert_eq!(std::fs::read(dest.join("plugin.wasm")).unwrap(), b"wasm-bytes");
        assert_eq!(std::fs::read(dest.join("extra").join("data.bin")).unwrap(), b"extra-data");
        // the "package" prefix should be stripped
        assert!(!dest.join("package").exists());
      })
    });
  }

  #[test]
  fn extract_tarball_rejects_inconsistent_wrapper() {
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_tarball(&[("package/plugin.wasm", b"wasm-bytes"), ("other/extra.bin", b"stray")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        let err = extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap_err();
        assert!(err.to_string().contains("Inconsistent npm tarball"), "got: {}", err);
      })
    });
  }

  #[test]
  fn extract_tarball_rejects_root_only_entries() {
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        // a single file with no wrapper directory — would have been silently dropped
        let tarball = create_test_tarball(&[("plugin.wasm", b"wasm-bytes")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        let err = extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap_err();
        assert!(err.to_string().contains("no extractable files"), "got: {}", err);
      })
    });
  }

  #[test]
  fn extract_tarball_accepts_leading_curdir_components() {
    // GNU tar's default output prefixes every entry with `./`. The wrapper-
    // detection logic must look past those leading `CurDir`s rather than
    // treating them as the first directory.
    use crate::environment::RealEnvironment;
    use crate::test_helpers::create_test_npm_tarball_raw_paths;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_npm_tarball_raw_paths(&[("./package/plugin.wasm", b"wasm-bytes"), ("./package/extra.bin", b"extra")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap();
        assert_eq!(std::fs::read(dest.join("plugin.wasm")).unwrap(), b"wasm-bytes");
        assert_eq!(std::fs::read(dest.join("extra.bin")).unwrap(), b"extra");
      })
    });
  }

  #[test]
  fn extract_tarball_rejects_absolute_path_entries() {
    // a tarball entry whose first component is `/` would otherwise pin the
    // wrapper to "/" and write the entry's tail under output_dir, mis-shaping
    // the extract. Reject before that mistake can take effect.
    use crate::environment::RealEnvironment;
    use crate::test_helpers::create_test_npm_tarball_raw_paths;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_npm_tarball_raw_paths(&[("/etc/passwd", b"pwned")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        let err = extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap_err();
        assert!(err.to_string().contains("non-relative top-level component"), "got: {}", err);
      })
    });
  }

  use crate::test_helpers::create_test_npm_tarball as create_test_tarball;

  #[test]
  fn registry_dir_segment_uses_host_for_normal_urls() {
    assert_eq!(registry_dir_segment("https://registry.npmjs.org"), "registry.npmjs.org");
    assert_eq!(registry_dir_segment("https://registry.npmjs.org/"), "registry.npmjs.org");
    // non-default ports are encoded so :443 vs :8443 don't share a directory
    assert_eq!(registry_dir_segment("http://localhost:8080"), "localhost_8080");
  }

  #[test]
  fn registry_dir_segment_registries_at_paths_of_a_host_get_distinct_segments() {
    let a = registry_dir_segment("https://example.com/npm/a/");
    let b = registry_dir_segment("https://example.com/npm/b/");
    assert_ne!(a, b);
    assert_ne!(a, registry_dir_segment("https://example.com"));
    assert!(a.starts_with("example.com_"), "got: {a}");
    assert_eq!(a, registry_dir_segment("https://example.com/npm/a"));
  }

  #[test]
  fn get_npm_extract_dir_puts_scoped_packages_in_a_scope_dir() {
    let environment = crate::environment::TestEnvironment::new();
    let npm_dir = environment.get_cache_dir().join("npm/registry.npmjs.org");
    assert_eq!(
      get_npm_extract_dir("registry.npmjs.org", "foo", "1.0.0", &environment),
      npm_dir.join("foo@1.0.0")
    );
    assert_eq!(
      get_npm_extract_dir("registry.npmjs.org", "@a/b__c", "1.0.0", &environment),
      npm_dir.join("@a").join("b__c@1.0.0")
    );
    assert_eq!(
      get_npm_extract_dir("registry.npmjs.org", "@a__b/c", "1.0.0", &environment),
      npm_dir.join("@a__b").join("c@1.0.0")
    );
  }

  #[test]
  fn registry_dir_segment_unparseable_urls_get_distinct_hashed_segments() {
    // distinct unparseable URLs must NOT share the literal "unknown" — a
    // collision there would silently mix two registries' tarballs in one dir.
    let a = registry_dir_segment("not a url at all");
    let b = registry_dir_segment("also not a url");
    assert!(a.starts_with("unknown_"), "got: {a}");
    assert!(b.starts_with("unknown_"), "got: {b}");
    assert_ne!(a, b);

    // deterministic: same input → same segment
    assert_eq!(a, registry_dir_segment("not a url at all"));
  }

  #[test]
  fn registry_dir_segment_hostless_urls_get_distinct_hashed_segments() {
    // `file:` URLs parse fine but have no host — historically also "unknown"
    let a = registry_dir_segment("file:///tmp/registry-a");
    let b = registry_dir_segment("file:///tmp/registry-b");
    assert!(a.starts_with("unknown_"), "got: {a}");
    assert!(b.starts_with("unknown_"), "got: {b}");
    assert_ne!(a, b);
  }

  #[test]
  fn extract_tarball_is_idempotent_when_dest_dir_exists() {
    // a second call must not re-extract; trusting that name@version is
    // immutable means we can fast-path-skip if dest_dir already exists.
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_tarball(&[("package/plugin.wasm", b"first-extract")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap();
        assert_eq!(std::fs::read(dest.join("plugin.wasm")).unwrap(), b"first-extract");

        // a second call with different bytes must NOT overwrite — we trust
        // dest_dir's existence to mean "already extracted"
        let different = create_test_tarball(&[("package/plugin.wasm", b"second-extract")]);
        extract_tarball_to_dir(&different, "checksum", &dest, &env).unwrap();
        assert_eq!(
          std::fs::read(dest.join("plugin.wasm")).unwrap(),
          b"first-extract",
          "dest_dir should not be re-extracted"
        );

        // and there shouldn't be any leftover temp dirs
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
          .unwrap()
          .filter_map(|e| e.ok())
          .map(|e| e.file_name())
          .filter(|name| name.to_string_lossy().contains(".tmp"))
          .collect();
        assert!(leftover.is_empty(), "expected no .tmp leftover, got {leftover:?}");
      })
    });
  }

  #[test]
  fn extract_tarball_fast_paths_when_dest_dir_exists_from_a_prior_extract() {
    // dest_dir is already populated (e.g. from a previous extract or a
    // concurrent winner that finished before we even started). The initial
    // path_exists check must short-circuit and leave the existing contents
    // alone.
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_tarball(&[("package/plugin.wasm", b"second-attempt")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("plugin.wasm"), b"winner").unwrap();

        extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap();
        assert_eq!(std::fs::read(dest.join("plugin.wasm")).unwrap(), b"winner");

        // no temp dir orphans
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
          .unwrap()
          .filter_map(|e| e.ok())
          .map(|e| e.file_name())
          .filter(|name| name.to_string_lossy().contains(".tmp"))
          .collect();
        assert!(leftover.is_empty(), "expected no .tmp leftover, got {leftover:?}");
      })
    });
  }

  /// Test-only seam to exercise the rename-race fallback in
  /// `extract_tarball_to_dir`. Production has no business calling this — the
  /// fast-path skip on existing `dest_dir` is part of the correctness story
  /// — so it lives here under `#[cfg(test)]` rather than as a module-private
  /// function that future production code could pick up by accident.
  fn extract_tarball_skipping_existence_check<E: Environment>(tarball_bytes: &[u8], dest_dir: &Path, environment: &E) -> Result<(), NpmResolutionError> {
    use crate::utils::fs::get_atomic_path;
    let temp_dir = get_atomic_path(environment, dest_dir);
    environment.mk_dir_all(&temp_dir)?;
    if let Err(err) = extract_tarball_to_dir_inner(tarball_bytes, &temp_dir, environment) {
      let _ = environment.remove_dir_all(&temp_dir);
      return Err(err);
    }
    match environment.rename(&temp_dir, dest_dir) {
      Ok(()) => Ok(()),
      Err(err) => {
        if environment.path_exists(dest_dir) {
          let _ = environment.remove_dir_all(&temp_dir);
          Ok(())
        } else {
          let _ = environment.remove_dir_all(&temp_dir);
          Err(err.into())
        }
      }
    }
  }

  #[test]
  fn extract_tarball_falls_back_when_rename_loses_to_a_concurrent_extract() {
    // exercise the path where the initial path_exists check returned false
    // but dest_dir is populated by another extract before our rename runs.
    // we call the test seam directly to skip the fast-path check and pre-
    // populate dest_dir so the rename collides — the function must accept
    // the winner and clean up its own temp dir rather than erroring.
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_tarball(&[("package/plugin.wasm", b"loser")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        // a winning concurrent extract has populated dest_dir with content.
        // a non-empty dest is what makes rename of our temp dir collide.
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("plugin.wasm"), b"winner").unwrap();

        extract_tarball_skipping_existence_check(&tarball, &dest, &env).unwrap();
        // winner's contents preserved
        assert_eq!(std::fs::read(dest.join("plugin.wasm")).unwrap(), b"winner");

        // our temp dir was cleaned up
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
          .unwrap()
          .filter_map(|e| e.ok())
          .map(|e| e.file_name())
          .filter(|name| name.to_string_lossy().contains(".tmp"))
          .collect();
        assert!(leftover.is_empty(), "expected no .tmp leftover, got {leftover:?}");
      })
    });
  }

  #[tokio::test]
  async fn download_with_auth_keeps_header_on_same_origin_redirect() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let start = "https://registry.example.com/foo";
    let redirected = "https://registry.example.com/foo/latest";
    environment.add_remote_file_redirect(start, redirected);
    environment.add_remote_file_bytes(redirected, b"ok".to_vec());

    let url = url::Url::parse(start).unwrap();
    let options = DownloadOptions {
      auth: Some("Bearer T"),
      ..Default::default()
    };
    let _ = Downloader::for_testing(&environment).download_file_err_404(&url, options).await.unwrap();

    assert_eq!(environment.take_remote_file_auth(start).as_deref(), Some("Bearer T"));
    assert_eq!(environment.take_remote_file_auth(redirected).as_deref(), Some("Bearer T"));
  }

  #[tokio::test]
  async fn download_with_auth_drops_header_on_cross_origin_redirect() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let start = "https://registry.example.com/foo";
    let cdn = "https://cdn.example.net/foo.tgz";
    environment.add_remote_file_redirect(start, cdn);
    environment.add_remote_file_bytes(cdn, b"tarball".to_vec());

    let url = url::Url::parse(start).unwrap();
    let options = DownloadOptions {
      auth: Some("Bearer T"),
      ..Default::default()
    };
    let _ = Downloader::for_testing(&environment).download_file_err_404(&url, options).await.unwrap();

    // initial registry request gets the token; CDN does not
    assert_eq!(environment.take_remote_file_auth(start).as_deref(), Some("Bearer T"));
    assert_eq!(environment.take_remote_file_auth(cdn), None);
  }

  #[tokio::test]
  async fn resolve_npm_from_registry_sends_auth_on_packument_and_tarball() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://private.example.com/foo/-/foo-1.0.0.tgz" } }
      }
    });
    environment.add_remote_file_bytes("https://private.example.com/foo", packument.to_string().into_bytes());
    let tarball = create_test_tarball(&[("package/plugin.wasm", b"wasm")]);
    let tarball_checksum = get_sha256_checksum(&tarball);
    environment.add_remote_file_bytes("https://private.example.com/foo/-/foo-1.0.0.tgz", tarball);

    let registry = NpmRegistryResolution {
      url: "https://private.example.com".to_string(),
      auth_header: Some("Bearer SECRET".to_string()),
      proxy: None,
    };
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let _ = resolve_npm_from_registry(
      ResolveNpmRegistryOptions {
        specifier: &specifier,
        checksum: Some(&tarball_checksum),
        detect_path: false,
        establish_checksum: false,
        registry: &registry,
        config_dir: None,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();

    assert_eq!(
      environment.take_remote_file_auth("https://private.example.com/foo").as_deref(),
      Some("Bearer SECRET")
    );
    assert_eq!(
      environment.take_remote_file_auth("https://private.example.com/foo/-/foo-1.0.0.tgz").as_deref(),
      Some("Bearer SECRET")
    );
  }

  #[tokio::test]
  async fn resolve_npm_from_registry_drops_auth_on_cross_origin_tarball() {
    // registry's packument points at a different host (a CDN) for the tarball —
    // the auth header must not be sent to the CDN.
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://cdn.example.net/foo-1.0.0.tgz" } }
      }
    });
    environment.add_remote_file_bytes("https://private.example.com/foo", packument.to_string().into_bytes());
    let tarball = create_test_tarball(&[("package/plugin.wasm", b"wasm")]);
    let tarball_checksum = get_sha256_checksum(&tarball);
    environment.add_remote_file_bytes("https://cdn.example.net/foo-1.0.0.tgz", tarball);

    let registry = NpmRegistryResolution {
      url: "https://private.example.com".to_string(),
      auth_header: Some("Bearer SECRET".to_string()),
      proxy: None,
    };
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: Some("1.0.0".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let _ = resolve_npm_from_registry(
      ResolveNpmRegistryOptions {
        specifier: &specifier,
        checksum: Some(&tarball_checksum),
        detect_path: false,
        establish_checksum: false,
        registry: &registry,
        config_dir: None,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    .unwrap();

    assert_eq!(
      environment.take_remote_file_auth("https://private.example.com/foo").as_deref(),
      Some("Bearer SECRET")
    );
    // tarball request is to a different origin — no credentials leak
    assert_eq!(environment.take_remote_file_auth("https://cdn.example.net/foo-1.0.0.tgz"), None);
  }

  /// Stages an npm registry tarball at the default registry so
  /// `resolve_process_plugin_executable_from_registry` can fetch it. Returns
  /// the tarball's SHA-256 so callers can plug it into plugin.json.
  fn stage_per_platform_npm_package(environment: &crate::environment::TestEnvironment, name: &str, version: &str, files: &[(&str, &[u8])]) -> String {
    let tarball = create_test_tarball(files);
    let checksum = get_sha256_checksum(&tarball);
    let packument = serde_json::json!({
      "versions": {
        version: { "dist": { "tarball": format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz") } }
      }
    });
    environment.add_remote_file_bytes(&format!("https://registry.npmjs.org/{name}"), packument.to_string().into_bytes());
    environment.add_remote_file_bytes(&format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"), tarball);
    checksum
  }

  fn process_plugin_manifest(reference: &str, checksum: &str) -> Vec<u8> {
    serde_json::json!({
      "schemaVersion": 2,
      "name": "foo",
      "version": "1.0.0",
      "linux-x86_64": { "reference": reference, "checksum": checksum },
    })
    .to_string()
    .into_bytes()
  }

  fn linux_environment(cpu_arch: &str) -> crate::environment::TestEnvironment {
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch(cpu_arch);
    environment
  }

  #[tokio::test]
  async fn process_plugin_executable_from_registry_aarch64_falls_back_to_x86_64() {
    // a process plugin manifest that only ships linux-x86_64 should still
    // resolve on linux/aarch64 — matches the HTTPS path's behavior.
    let environment = linux_environment("aarch64");
    // the per-platform package ships the executable inside its tarball.
    // The checksum in plugin.json is the tarball's SHA-256, not the binary's.
    let tarball_checksum = stage_per_platform_npm_package(&environment, "foo-linux-x86_64", "1.0.0", &[("package/foo", b"fake-binary-contents")]);
    let manifest = process_plugin_manifest("npm:foo-linux-x86_64@1.0.0/foo", &tarball_checksum);

    let executable = resolve_process_plugin_executable_from_registry(&manifest, None, &Downloader::for_testing(&environment))
      .await
      .unwrap()
      .unwrap();
    assert_eq!(executable.name, "foo");
    assert_eq!(executable.version, "1.0.0");
    // the executable is in the per-platform package extracted in the npm cache
    assert_eq!(
      executable.executable_path,
      environment.get_cache_dir().join("npm/registry.npmjs.org/foo-linux-x86_64@1.0.0/foo")
    );
    assert_eq!(environment.read_file_bytes(&executable.executable_path).unwrap(), b"fake-binary-contents");
  }

  #[tokio::test]
  async fn process_plugin_executable_from_registry_verifies_checksum() {
    let environment = linux_environment("x86_64");
    let tarball_checksum = stage_per_platform_npm_package(&environment, "foo-linux-x86_64", "1.0.0", &[("package/foo", b"fake-binary-contents")]);
    let manifest = process_plugin_manifest("npm:foo-linux-x86_64@1.0.0/foo", "wrong");

    // errors on the download and also when the package is already in the npm cache
    for _ in 0..2 {
      let err = resolve_process_plugin_executable_from_registry(&manifest, None, &Downloader::for_testing(&environment))
        .await
        .err()
        .unwrap();
      assert_eq!(
        err.to_string(),
        format!(
          concat!(
            "Resolving npm dependency for process plugin 'foo': Invalid checksum for npm package foo-linux-x86_64@1.0.0. ",
            "The tarball's contents don't match the expected SHA-256.\n\n",
            "The checksum did not match the expected checksum.\n\nActual: {}\nExpected: wrong"
          ),
          tarball_checksum
        ),
      );
    }
  }

  #[tokio::test]
  async fn process_plugin_executable_from_registry_rejects_command() {
    // the executable in the npm package is what's run, so a command can't say otherwise
    let environment = linux_environment("x86_64");
    let manifest = serde_json::json!({
      "schemaVersion": 2,
      "name": "foo",
      "version": "1.0.0",
      "any": { "reference": "npm:foo-any@1.0.0/foo", "checksum": "0".repeat(64), "command": ["node", "./main.mjs"] },
    })
    .to_string()
    .into_bytes();
    let err = resolve_process_plugin_executable_from_registry(&manifest, None, &Downloader::for_testing(&environment))
      .await
      .err()
      .unwrap();
    assert_eq!(
      err.to_string(),
      "npm reference in plugin 'foo' can't have a command, which is only for a zip file: npm:foo-any@1.0.0/foo"
    );
  }

  #[tokio::test]
  async fn process_plugin_executable_from_registry_rejects_unversioned_reference() {
    // plugin.json must pin a version for its per-platform npm reference —
    // we need a specific tarball to verify against the checksum.
    let environment = linux_environment("x86_64");
    let manifest = process_plugin_manifest("npm:foo-linux-x86_64/foo", &"0".repeat(64));
    let err = resolve_process_plugin_executable_from_registry(&manifest, None, &Downloader::for_testing(&environment))
      .await
      .err()
      .unwrap();
    assert_eq!(
      err.to_string(),
      "npm reference in plugin 'foo' must include a version: npm:foo-linux-x86_64/foo"
    );
  }

  #[tokio::test]
  async fn process_plugin_executable_from_node_modules_resolves_like_node() {
    struct Case {
      description: &'static str,
      /// Each one's original path and the symlink to it.
      symlinks: &'static [(&'static str, &'static str)],
      plugin_dir: &'static str,
      executables: &'static [&'static str],
      config_dir: &'static str,
      expected: &'static str,
    }

    let cases = [
      Case {
        description: "hoisted",
        symlinks: &[],
        plugin_dir: "/repo/node_modules/foo",
        executables: &["/repo/node_modules/@foo/linux/bin/foo"],
        config_dir: "/repo",
        expected: "/repo/node_modules/@foo/linux/bin/foo",
      },
      Case {
        description: "nested is preferred over hoisted",
        symlinks: &[],
        plugin_dir: "/repo/node_modules/foo",
        executables: &[
          "/repo/node_modules/@foo/linux/bin/foo",
          "/repo/node_modules/foo/node_modules/@foo/linux/bin/foo",
        ],
        config_dir: "/repo",
        expected: "/repo/node_modules/foo/node_modules/@foo/linux/bin/foo",
      },
      Case {
        description: "from where the plugin is and not the config file",
        symlinks: &[],
        plugin_dir: "/repo/node_modules/foo",
        executables: &["/repo/node_modules/@foo/linux/bin/foo", "/repo/packages/a/node_modules/@foo/linux/bin/foo"],
        config_dir: "/repo/packages/a",
        expected: "/repo/node_modules/@foo/linux/bin/foo",
      },
      Case {
        description: "pnpm",
        symlinks: &[
          ("/repo/node_modules/.pnpm/foo@1.0.0/node_modules/foo", "/repo/node_modules/foo"),
          (
            "/repo/node_modules/.pnpm/@foo+linux@1.0.0/node_modules/@foo/linux",
            "/repo/node_modules/.pnpm/foo@1.0.0/node_modules/@foo/linux",
          ),
        ],
        plugin_dir: "/repo/node_modules/.pnpm/foo@1.0.0/node_modules/foo",
        executables: &["/repo/node_modules/.pnpm/@foo+linux@1.0.0/node_modules/@foo/linux/bin/foo"],
        config_dir: "/repo",
        expected: "/repo/node_modules/.pnpm/@foo+linux@1.0.0/node_modules/@foo/linux/bin/foo",
      },
    ];

    for case in cases {
      let environment = linux_environment("x86_64");
      // neither the version nor the checksum need to match
      let manifest = process_plugin_manifest("npm:@foo/linux@9.9.9/bin/foo", "wrong");
      environment.mk_dir_all(case.plugin_dir).unwrap();
      environment.write_file_bytes(Path::new(case.plugin_dir).join("plugin.json"), &manifest).unwrap();
      for executable in case.executables {
        environment.mk_dir_all(Path::new(executable).parent().unwrap()).unwrap();
        environment.write_file(executable, "executable").unwrap();
      }
      environment.mk_dir_all(case.config_dir).unwrap();
      for (original, link) in case.symlinks {
        environment.add_canonical_symlink(link, original);
      }

      let specifier = NpmSpecifier {
        name: "foo".to_string(),
        version: None,
        path: "plugin.json".to_string(),
      };
      let resolved = resolve_npm_from_node_modules(
        &specifier,
        Path::new(case.config_dir),
        AutoInstallPlugins::Never,
        &Downloader::for_testing(&environment),
      )
      .await
      .unwrap();
      let executable = resolved.pre_resolved_executable.unwrap();
      assert_eq!(executable.executable_path, PathBuf::from(case.expected), "{}", case.description);
      assert_eq!(executable.name, "foo");
      assert_eq!(executable.version, "1.0.0");
      assert!(matches!(executable.location, NpmExecutableLocation::InPlace));
    }
  }

  #[tokio::test]
  async fn process_plugin_executable_from_node_modules_falls_back_to_registry() {
    const PACKUMENT_URL: &str = "https://registry.npmjs.org/foo-linux";
    let environment = linux_environment("x86_64");
    environment.mk_dir_all("/node_modules/foo").unwrap();
    let checksum = stage_per_platform_npm_package(&environment, "foo-linux", "1.0.0", &[("package/foo", b"contents")]);
    let resolve = async |reference: &str, checksum: &str, auto_install: AutoInstallPlugins| {
      resolve_process_plugin_executable_from_node_modules(
        &process_plugin_manifest(reference, checksum),
        Path::new("/node_modules/foo"),
        Path::new("/"),
        auto_install,
        &Downloader::for_testing(&environment),
      )
      .await
      .map(|executable| executable.unwrap())
    };
    let message = concat!(
      "Could not find foo-linux in node_modules, which has the executable of process plugin 'foo' for this platform. ",
      "Make sure the optional dependencies of the plugin's package are installed. Failed getting it from the npm registry: "
    );
    const REFERENCE: &str = "npm:foo-linux@1.0.0/foo";

    // only downloaded when that's allowed
    for auto_install in [AutoInstallPlugins::Never, AutoInstallPlugins::Wasm] {
      let err = resolve(REFERENCE, &checksum, auto_install).await.err().unwrap();
      assert_eq!(dprint_core::plugins::error_to_string(&err), format!("{}{}", message, not_installed_error()));
    }
    assert_eq!(environment.remote_file_request_count(PACKUMENT_URL), 0);

    // it's verified because it's not from node_modules
    let err = resolve(REFERENCE, "wrong", AutoInstallPlugins::Always).await.err().unwrap();
    assert!(dprint_core::plugins::error_to_string(&err).starts_with(message), "{:#}", err);
    assert!(
      dprint_core::plugins::error_to_string(&err).contains("Invalid checksum for npm package foo-linux@1.0.0"),
      "{:#}",
      err
    );
    let err = resolve("npm:foo-linux/foo", &checksum, AutoInstallPlugins::Always).await.err().unwrap();
    assert!(dprint_core::plugins::error_to_string(&err).contains("must include a version"), "{:#}", err);
    // the version isn't known, so it can't be in the cache
    let err = resolve("npm:foo-linux/foo", &checksum, AutoInstallPlugins::Never).await.err().unwrap();
    assert_eq!(dprint_core::plugins::error_to_string(&err), format!("{}{}", message, not_installed_error()));

    // then the cached one is used without downloading it
    for auto_install in [AutoInstallPlugins::Always, AutoInstallPlugins::Wasm, AutoInstallPlugins::Never] {
      let executable = resolve(REFERENCE, &checksum, auto_install).await.unwrap();
      assert_eq!(
        executable.executable_path,
        environment.get_cache_dir().join("npm/registry.npmjs.org/foo-linux@1.0.0/foo")
      );
      assert!(matches!(executable.location, NpmExecutableLocation::NpmCache { tarball_checksum } if tarball_checksum == checksum));
    }
    // once for the wrong checksum, which isn't kept, and once after
    assert_eq!(environment.remote_file_request_count(PACKUMENT_URL), 2);

    // until it's in node_modules
    environment.mk_dir_all("/node_modules/foo-linux").unwrap();
    environment.write_file("/node_modules/foo-linux/foo", "contents").unwrap();
    let executable = resolve(REFERENCE, &checksum, AutoInstallPlugins::Always).await.unwrap();
    assert_eq!(executable.executable_path, PathBuf::from("/node_modules/foo-linux/foo"));
    assert!(matches!(executable.location, NpmExecutableLocation::InPlace));

    // which is trusted to have the executable
    environment.remove_file("/node_modules/foo-linux/foo").unwrap();
    let err = resolve(REFERENCE, &checksum, AutoInstallPlugins::Always).await.err().unwrap();
    assert_eq!(
      err.to_string(),
      format!(
        "{} for foo did not contain the executable at the path given by the plugin.json reference (foo).",
        Path::new("/node_modules").join("foo-linux").display()
      )
    );

    // doesn't escape the package
    environment.write_file("/node_modules/other", "").unwrap();
    for reference in [
      "npm:foo-linux@1.0.0/../other",
      "npm:../foo-linux@1.0.0/foo",
      "npm:foo-linux@1.0.0//node_modules/other",
    ] {
      assert!(resolve(reference, &checksum, AutoInstallPlugins::Always).await.is_err(), "{}", reference);
    }
  }

  #[cfg(windows)]
  #[tokio::test]
  async fn process_plugin_executable_on_another_machine_needs_to_be_allowed_in_the_editors() {
    let plugin_dir = Path::new("/repo/node_modules/foo");
    let manifest = process_plugin_manifest("npm:foo-linux@1.0.0/foo", "");
    // the package or only the executable
    for (link, original) in [
      ("/repo/node_modules/foo-linux", r"\\server\share\foo-linux"),
      ("/repo/node_modules/foo-linux/foo", r"\\server\share\foo"),
    ] {
      let environment = linux_environment("x86_64");
      environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
      environment.mk_dir_all(plugin_dir).unwrap();
      environment.mk_dir_all(Path::new(link).parent().unwrap()).unwrap();
      environment.symlink(original, link).unwrap();
      let err = resolve_process_plugin_executable_from_node_modules(
        &manifest,
        plugin_dir,
        Path::new("/repo"),
        AutoInstallPlugins::Always,
        &Downloader::for_testing(&environment),
      )
      .await
      .err()
      .unwrap();
      assert!(err.as_untrusted_download().is_some(), "{:#}", err);
    }
  }

  #[tokio::test]
  async fn ensure_npm_package_extracted_replaces_dir_without_recorded_checksum() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let tarball_checksum = stage_per_platform_npm_package(&environment, "foo", "1.0.0", &[("package/file.txt", b"new")]);
    let registry = resolve_registry_for_package("foo", None, &environment).unwrap();
    let extract_dir = environment.get_cache_dir().join("npm/registry.npmjs.org/foo@1.0.0");
    environment.mk_dir_all(&extract_dir).unwrap();
    environment.write_file(extract_dir.join("file.txt"), "old").unwrap();
    environment.write_file(extract_dir.join("stale.txt"), "old").unwrap();

    let package = ensure_npm_package_extracted("foo", "1.0.0", &registry, &Downloader::for_testing(&environment))
      .await
      .unwrap();
    assert_eq!(package.dir, extract_dir);
    assert_eq!(package.tarball_checksum, tarball_checksum);
    assert!(package.is_first_download);
    assert_eq!(environment.read_file(extract_dir.join("file.txt")).unwrap(), "new");
    assert!(!environment.path_exists(extract_dir.join("stale.txt")));

    // now it has a recorded checksum, so it's used as-is
    environment.write_file(extract_dir.join("file.txt"), "kept").unwrap();
    let package = ensure_npm_package_extracted("foo", "1.0.0", &registry, &Downloader::for_testing(&environment))
      .await
      .unwrap();
    assert_eq!(package.tarball_checksum, tarball_checksum);
    assert!(!package.is_first_download);
    assert_eq!(environment.read_file(extract_dir.join("file.txt")).unwrap(), "kept");
    assert_eq!(environment.remote_file_request_count("https://registry.npmjs.org/foo/-/foo-1.0.0.tgz"), 1);
  }

  #[tokio::test]
  async fn resolve_npm_from_node_modules_process_plugin_rejects_bad_schema_version() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let manifest = serde_json::json!({
      "schemaVersion": 1,
      "name": "foo",
      "version": "1.0.0",
    });
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", &manifest.to_string()).unwrap();
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: None,
      path: "plugin.json".to_string(),
    };
    let err = match resolve_npm_from_node_modules(
      &specifier,
      std::path::Path::new("/"),
      AutoInstallPlugins::Always,
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    assert!(
      dprint_core::plugins::error_to_string(&err).contains("schema version"),
      "expected schema-version error, got: {}",
      dprint_core::plugins::error_to_string(&err)
    );
  }

  #[tokio::test]
  async fn resolve_npm_from_node_modules_process_plugin_rejects_https_reference() {
    // an npm-installed process plugin can't reference its platform binary
    // over the network — the whole point of installing via npm is to avoid
    // surprise HTTP fetches at format time.
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.set_os("linux");
    environment.set_cpu_arch("x86_64");
    let manifest = serde_json::json!({
      "schemaVersion": 2,
      "name": "foo",
      "version": "1.0.0",
      "linux-x86_64": {
        "reference": "https://example.com/foo-linux-x86_64.zip",
        "checksum": "deadbeef",
      },
    });
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", &manifest.to_string()).unwrap();
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: None,
      path: "plugin.json".to_string(),
    };
    let err = match resolve_npm_from_node_modules(
      &specifier,
      std::path::Path::new("/"),
      AutoInstallPlugins::Always,
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("Network references aren't allowed"), "got: {msg}");
    assert!(msg.contains("https://example.com/foo-linux-x86_64.zip"), "got: {msg}");
  }

  #[tokio::test]
  async fn resolve_npm_from_registry_suggests_plugin_json_when_wasm_missing() {
    // user wrote `npm:@dprint/exec@0.6.2` (defaulting to plugin.wasm) but the
    // package ships a plugin.json instead. The error should tell them to
    // reference plugin.json, not just "Is the package a dprint plugin?".
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "versions": { "0.6.2": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/exec/-/exec-0.6.2.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/@dprint/exec", packument.to_string().into_bytes());
    let tarball = create_test_tarball(&[("package/plugin.json", br#"{"schemaVersion":2,"name":"exec","version":"0.6.2"}"#)]);
    let tarball_checksum = get_sha256_checksum(&tarball);
    environment.add_remote_file_bytes("https://registry.npmjs.org/@dprint/exec/-/exec-0.6.2.tgz", tarball);

    let registry = NpmRegistryResolution {
      url: "https://registry.npmjs.org".to_string(),
      auth_header: None,
      proxy: None,
    };
    let specifier = NpmSpecifier {
      name: "@dprint/exec".to_string(),
      version: Some("0.6.2".to_string()),
      path: "plugin.wasm".to_string(),
    };
    let err = match resolve_npm_from_registry(
      ResolveNpmRegistryOptions {
        specifier: &specifier,
        checksum: Some(&tarball_checksum),
        detect_path: false,
        establish_checksum: false,
        registry: &registry,
        config_dir: None,
      },
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("plugin.json instead"), "got: {msg}");
    assert!(msg.contains("npm:@dprint/exec@0.6.2/plugin.json"), "got: {msg}");
  }

  #[test]
  fn find_npm_plugin_local_path_suggests_plugin_json_when_wasm_missing() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/node_modules/@dprint/exec").unwrap();
    environment
      .write_file(
        "/node_modules/@dprint/exec/plugin.json",
        r#"{"schemaVersion":2,"name":"exec","version":"0.6.2"}"#,
      )
      .unwrap();

    let specifier = NpmSpecifier {
      name: "@dprint/exec".to_string(),
      version: None,
      path: "plugin.wasm".to_string(),
    };
    let err = find_npm_plugin_local_path(&specifier, std::path::Path::new("/"), &environment).unwrap_err();
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("plugin.json instead"), "got: {msg}");
    // unversioned suggestion should not pin a version
    assert!(msg.contains("npm:@dprint/exec/plugin.json"), "got: {msg}");
  }

  #[test]
  fn find_npm_plugin_local_path_no_alternate_when_neither_present() {
    // package directory exists but contains nothing useful — falls back to
    // the generic "Is the package a dprint plugin?" message.
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/README.md", "hi").unwrap();

    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: None,
      path: "plugin.wasm".to_string(),
    };
    let err = find_npm_plugin_local_path(&specifier, std::path::Path::new("/"), &environment).unwrap_err();
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("Is the package a dprint plugin?"), "got: {msg}");
    assert!(!msg.contains("instead"), "got: {msg}");
  }

  #[tokio::test]
  async fn resolve_npm_from_node_modules_missing_package_suggests_versioned_specifier_wasm() {
    // user wrote `npm:@dprint/typescript` but hasn't run `npm install`. The
    // error should not just say "npm install" — it should also offer a
    // ready-to-paste `npm:<name>@<version>` alternative. For wasm plugins we
    // skip the checksum (it's optional and would be noise).
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "0.99.0" },
      "versions": { "0.99.0": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.99.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/@dprint/typescript", packument.to_string().into_bytes());

    let specifier = NpmSpecifier {
      name: "@dprint/typescript".to_string(),
      version: None,
      path: "plugin.wasm".to_string(),
    };
    let err = match resolve_npm_from_node_modules(
      &specifier,
      std::path::Path::new("/"),
      AutoInstallPlugins::Always,
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("Could not find @dprint/typescript in node_modules"), "got: {msg}");
    assert!(msg.contains("npm install @dprint/typescript"), "got: {msg}");
    // suggestion includes the resolved latest version, no checksum for wasm
    assert!(msg.contains("npm:@dprint/typescript@0.99.0"), "got: {msg}");
    assert!(!msg.contains("npm:@dprint/typescript@0.99.0@"), "wasm shouldn't carry a checksum: {msg}");
  }

  #[tokio::test]
  async fn resolve_npm_from_node_modules_missing_package_suggests_versioned_specifier_process() {
    // for process plugins (path is plugin.json), keep the path component in
    // the suggestion. The checksum requirement is surfaced by the next
    // resolve step (which quotes the exact SHA to use), so we don't bake it
    // into this message.
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "0.6.2" },
      "versions": { "0.6.2": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/exec/-/exec-0.6.2.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/@dprint/exec", packument.to_string().into_bytes());
    // intentionally no tarball mock — confirms we don't fetch it for the suggestion

    let specifier = NpmSpecifier {
      name: "@dprint/exec".to_string(),
      version: None,
      path: "plugin.json".to_string(),
    };
    let err = match resolve_npm_from_node_modules(
      &specifier,
      std::path::Path::new("/"),
      AutoInstallPlugins::Always,
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("Could not find @dprint/exec in node_modules"), "got: {msg}");
    assert!(msg.contains("npm:@dprint/exec@0.6.2/plugin.json"), "got: {msg}");
    // no checksum appended — the next step explains that requirement
    assert!(!msg.contains("npm:@dprint/exec@0.6.2/plugin.json@"), "got: {msg}");
  }

  #[tokio::test]
  async fn resolve_npm_from_node_modules_missing_package_falls_back_when_registry_unreachable() {
    // the registry is unreachable (no mocks set up) — the error degrades
    // gracefully to the bare "npm install" hint rather than swallowing
    // the original miss with a confusing network error.
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();

    let specifier = NpmSpecifier {
      name: "@dprint/typescript".to_string(),
      version: None,
      path: "plugin.wasm".to_string(),
    };
    let err = match resolve_npm_from_node_modules(
      &specifier,
      std::path::Path::new("/"),
      AutoInstallPlugins::Always,
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("Could not find @dprint/typescript in node_modules"), "got: {msg}");
    assert!(msg.contains("npm install @dprint/typescript"), "got: {msg}");
    // no version suggestion when we couldn't reach the registry
    assert!(!msg.contains("OR specify a version (ex."), "got: {msg}");
  }

  #[tokio::test]
  async fn resolve_npm_from_node_modules_process_plugin_rejects_non_process_kind() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let manifest = serde_json::json!({
      "schemaVersion": 2,
      "kind": "other",
      "name": "foo",
      "version": "1.0.0",
    });
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", &manifest.to_string()).unwrap();
    let specifier = NpmSpecifier {
      name: "foo".to_string(),
      version: None,
      path: "plugin.json".to_string(),
    };
    let err = match resolve_npm_from_node_modules(
      &specifier,
      std::path::Path::new("/"),
      AutoInstallPlugins::Always,
      &Downloader::for_testing(&environment),
    )
    .await
    {
      Ok(_) => panic!("expected an error"),
      Err(e) => e,
    };
    assert!(
      dprint_core::plugins::error_to_string(&err).contains("Unsupported plugin kind: other"),
      "expected unsupported-kind error, got: {}",
      dprint_core::plugins::error_to_string(&err)
    );
  }

  #[cfg(unix)]
  #[test]
  fn extract_tarball_preserves_exec_bits_via_env_set_permissions() {
    use crate::environment::RealEnvironment;
    use crate::test_helpers::create_test_npm_tarball_with_modes;
    use std::os::unix::fs::PermissionsExt;
    RealEnvironment::run_test_with_real_env(|env| {
      Box::pin(async move {
        let tarball = create_test_npm_tarball_with_modes(&[("package/plugin.wasm", b"wasm", 0o644), ("package/scripts/run.sh", b"#!/bin/sh\n", 0o755)]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extracted");

        extract_tarball_to_dir(&tarball, "checksum", &dest, &env).unwrap();

        let exec_mode = std::fs::metadata(dest.join("scripts").join("run.sh")).unwrap().permissions().mode() & 0o777;
        assert_eq!(exec_mode, 0o755, "expected exec bits preserved");
        let plain_mode = std::fs::metadata(dest.join("plugin.wasm")).unwrap().permissions().mode() & 0o777;
        // 0o644 is the default — set_permissions is skipped for it
        assert_eq!(plain_mode, 0o644);
      })
    });
  }
}
