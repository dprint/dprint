use boxed_error::Boxed;
use deno_terminal::colors;
use std::path::Path;
use thiserror::Error;
use url::Url;

use super::DownloadError;
use super::PathSource;
use crate::cache::HttpCache;
use crate::cache::HttpCacheSys;
use crate::cache::RemoteCacheMode;
use crate::cache::SerializedCachedUrlMetadata;
use crate::environment::CacheValidators;
use crate::environment::CanonicalizedPathBuf;
use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::plugins::AutoInstallError;
use crate::plugins::config_file_not_installed_error;
use crate::plugins::config_file_reload_error;
use crate::utils::DownloadPolicy;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use crate::utils::RemotePathSource;
use crate::utils::UntrustedDownloadError;
use dprint_core::plugins::error_to_string;

const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Boxed)]
pub struct ResolveUrlOrFilePathError(pub Box<ResolveUrlOrFilePathErrorKind>);

#[derive(Debug, Error)]
pub enum ResolveUrlOrFilePathErrorKind {
  #[error(transparent)]
  Download(#[from] DownloadError),
  #[error(transparent)]
  UntrustedDownload(#[from] UntrustedDownloadError),
  #[error(transparent)]
  AutoInstall(#[from] AutoInstallError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error(transparent)]
  UrlParse(#[from] url::ParseError),
  #[error("Failed converting '{source_display}' to string")]
  InvalidUtf8 {
    source_display: String,
    #[source]
    err: std::string::FromUtf8Error,
  },
  #[error("Cannot resolve npm specifier as a URL or file path")]
  NpmSpecifierNotUrlOrFilePath,
  #[error("Cannot fetch bytes directly for an npm specifier")]
  CannotFetchNpmSpecifierBytes,
  #[error("Error downloading {url} - 404 Not Found")]
  NotFound { url: Url },
  #[error("Too many redirects for {url}")]
  TooManyRedirects { url: Url },
  #[error("Error downloading {url} - 304 Not Modified without a cached response")]
  NotModifiedWithoutCache { url: Url },
  #[error("Problem converting file url `{0}` to file path.")]
  FileUrlConversion(String),
  #[error("Failed to get home directory path")]
  NoHomeDir,
  #[error("Cannot resolve a relative path against an npm specifier")]
  RelativePathAgainstNpmSpecifier,
}

impl ResolveUrlOrFilePathError {
  pub fn is_host_not_allowed(&self) -> bool {
    match self.as_kind() {
      ResolveUrlOrFilePathErrorKind::Download(err) => err.is_host_not_allowed(),
      ResolveUrlOrFilePathErrorKind::UntrustedDownload(_)
      | ResolveUrlOrFilePathErrorKind::AutoInstall(_)
      | ResolveUrlOrFilePathErrorKind::Io(_)
      | ResolveUrlOrFilePathErrorKind::UrlParse(_)
      | ResolveUrlOrFilePathErrorKind::InvalidUtf8 { .. }
      | ResolveUrlOrFilePathErrorKind::NpmSpecifierNotUrlOrFilePath
      | ResolveUrlOrFilePathErrorKind::CannotFetchNpmSpecifierBytes
      | ResolveUrlOrFilePathErrorKind::NotFound { .. }
      | ResolveUrlOrFilePathErrorKind::TooManyRedirects { .. }
      | ResolveUrlOrFilePathErrorKind::NotModifiedWithoutCache { .. }
      | ResolveUrlOrFilePathErrorKind::FileUrlConversion(_)
      | ResolveUrlOrFilePathErrorKind::NoHomeDir
      | ResolveUrlOrFilePathErrorKind::RelativePathAgainstNpmSpecifier => false,
    }
  }

  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self.as_kind() {
      ResolveUrlOrFilePathErrorKind::UntrustedDownload(err) => Some(err),
      ResolveUrlOrFilePathErrorKind::Download(err) => err.as_untrusted_download(),
      ResolveUrlOrFilePathErrorKind::AutoInstall(_)
      | ResolveUrlOrFilePathErrorKind::Io(_)
      | ResolveUrlOrFilePathErrorKind::UrlParse(_)
      | ResolveUrlOrFilePathErrorKind::InvalidUtf8 { .. }
      | ResolveUrlOrFilePathErrorKind::NpmSpecifierNotUrlOrFilePath
      | ResolveUrlOrFilePathErrorKind::CannotFetchNpmSpecifierBytes
      | ResolveUrlOrFilePathErrorKind::NotFound { .. }
      | ResolveUrlOrFilePathErrorKind::TooManyRedirects { .. }
      | ResolveUrlOrFilePathErrorKind::NotModifiedWithoutCache { .. }
      | ResolveUrlOrFilePathErrorKind::FileUrlConversion(_)
      | ResolveUrlOrFilePathErrorKind::NoHomeDir
      | ResolveUrlOrFilePathErrorKind::RelativePathAgainstNpmSpecifier => None,
    }
  }
}

#[derive(Debug, Clone)]
pub struct ResolvedFilePathWithBytes {
  pub source: PathSource,
  pub is_first_download: bool,
  pub content: Vec<u8>,
}

impl ResolvedFilePathWithBytes {
  pub fn into_text(self) -> Result<ResolvedFilePathWithText, ResolveUrlOrFilePathError> {
    let source_display = self.source.display().to_string();
    let content = String::from_utf8(self.content).map_err(|err| ResolveUrlOrFilePathErrorKind::InvalidUtf8 { source_display, err }.into_box())?;
    Ok(ResolvedFilePathWithText {
      source: self.source,
      content,
      is_first_download: self.is_first_download,
    })
  }
}

#[derive(Debug, Clone)]
pub struct ResolvedFilePathWithText {
  pub source: PathSource,
  pub is_first_download: bool,
  pub content: String,
}

impl ResolvedFilePathWithText {
  pub fn as_ref(&self) -> ResolvedFilePathWithTextRef<'_> {
    ResolvedFilePathWithTextRef {
      source: &self.source,
      content: &self.content,
    }
  }
}

#[derive(Debug, Clone, Copy)]
pub struct ResolvedFilePathWithTextRef<'a> {
  pub source: &'a PathSource,
  pub content: &'a str,
}

pub async fn resolve_url_or_file_path_to_file_with_cache<TEnvironment: Environment>(
  url_or_file_path: &str,
  base: &PathSource,
  cache_mode: RemoteCacheMode,
  downloader: &Downloader<TEnvironment>,
) -> Result<ResolvedFilePathWithBytes, ResolveUrlOrFilePathError> {
  let environment = downloader.environment();
  let path_source = resolve_url_or_file_path_to_path_source(url_or_file_path, base, environment)?;

  match &path_source {
    PathSource::Remote(remote_path_source) => resolve_url_to_file_with_cache(&remote_path_source.url, cache_mode, downloader).await,
    PathSource::Local(local_path_source) => {
      let content = environment.read_file_bytes(&local_path_source.path)?;
      Ok(ResolvedFilePathWithBytes {
        source: path_source,
        is_first_download: false,
        content,
      })
    }
    PathSource::Npm(_) => Err(ResolveUrlOrFilePathErrorKind::NpmSpecifierNotUrlOrFilePath.into_box()),
  }
}

/// Gets whether a response for the url is cached, even when it's stale.
pub fn is_url_cached(url: &Url, environment: &impl Environment) -> bool {
  let cache = HttpCache::new(environment.clone(), environment.get_cache_dir().join("remote"));
  matches!(read_cached_chain(&cache, url, |_| true), Ok(Some(_)))
}

/// Resolves the url using the cached response while the cache mode uses it
/// (see `RemoteCacheMode::uses_cached_at`). Otherwise, the server is asked
/// for a newer response, which it can answer with 304 Not Modified when the
/// cached one is still current. A cached response that isn't used is used
/// when the server can't be reached.
async fn resolve_url_to_file_with_cache<TEnvironment: Environment>(
  url: &Url,
  cache_mode: RemoteCacheMode,
  downloader: &Downloader<TEnvironment>,
) -> Result<ResolvedFilePathWithBytes, ResolveUrlOrFilePathError> {
  let environment = downloader.environment();
  let cache = HttpCache::new(environment.clone(), environment.get_cache_dir().join("remote"));

  if let Some(cached) = read_cached_chain(&cache, url, |metadata| cache.uses_cached(metadata, cache_mode))? {
    return Ok(cached);
  }

  if let RemoteCacheMode::CacheOnly { reload } = cache_mode {
    return Err(
      if reload && is_url_cached(url, environment) {
        config_file_reload_error(url.as_str())
      } else {
        config_file_not_installed_error(url.as_str())
      }
      .into(),
    );
  }

  match download_through_cache(&cache, url, cache_mode, downloader).await {
    Ok(Some(result)) => Ok(result),
    Ok(None) => Err(ResolveUrlOrFilePathErrorKind::NotFound { url: url.clone() }.into_box()),
    Err(err) => match read_cached_chain(&cache, url, |_| true) {
      // one that needs to be allowed (ex. in an editor) isn't a failure to reach the server, so
      // the next check isn't deferred, which would be for the cli too
      Ok(Some(cached)) if err.as_untrusted_download().is_some() => Ok(cached),
      // the user chose to not connect to it, so only say so when they ask to
      Ok(Some(cached)) if err.is_host_not_allowed() && cache_mode != RemoteCacheMode::Reload => Ok(cached),
      Ok(Some(cached)) => {
        log_warn!(
          environment,
          "{} Failed checking for a newer version of {}, so using the cached one.\n    {}",
          colors::yellow("Warning"),
          url,
          error_to_string(&err)
        );
        if !err.is_host_not_allowed() {
          defer_next_check(&cache, url);
        }
        Ok(cached)
      }
      // the download error is the useful one
      Ok(None) | Err(_) => Err(err),
    },
  }
}

/// Reads the cached response of the url, following cached redirects. Returns
/// `None` when any response in the chain isn't cached or isn't one to use.
///
/// The whole chain is checked because a redirect target might only be valid
/// for a short time (ex. a signed url), so it should be requested again via
/// the original url rather than directly.
fn read_cached_chain<Sys: HttpCacheSys>(
  cache: &HttpCache<Sys>,
  url: &Url,
  is_usable: impl Fn(&SerializedCachedUrlMetadata) -> bool,
) -> Result<Option<ResolvedFilePathWithBytes>, ResolveUrlOrFilePathError> {
  let mut current_url = url.clone();
  for _ in 0..=MAX_REDIRECTS {
    let key = cache.cache_item_key(&current_url)?;
    let Some(entry) = cache.get(&key)? else {
      return Ok(None);
    };
    if !is_usable(&entry.metadata) {
      return Ok(None);
    }
    if let Some(location) = entry.metadata.headers.get("location") {
      current_url = current_url.join(location)?;
      continue;
    }
    return Ok(Some(ResolvedFilePathWithBytes {
      source: PathSource::Remote(RemotePathSource { url: current_url }),
      is_first_download: false,
      content: entry.content,
    }));
  }
  Err(ResolveUrlOrFilePathErrorKind::TooManyRedirects { url: url.clone() }.into_box())
}

/// Refreshes the time of the stale cached responses in the url's chain so the
/// server isn't asked about them on every run while it can't be reached, but
/// once they're stale again.
fn defer_next_check<Sys: HttpCacheSys>(cache: &HttpCache<Sys>, url: &Url) {
  let mut current_url = url.clone();
  for _ in 0..=MAX_REDIRECTS {
    let Ok(key) = cache.cache_item_key(&current_url) else {
      return;
    };
    let Ok(Some(entry)) = cache.get(&key) else {
      return;
    };
    if !cache.uses_cached(&entry.metadata, RemoteCacheMode::Use) {
      // ignore errors
      _ = cache.set(&current_url, entry.metadata.headers.clone(), &entry.content);
    }
    let Some(location) = entry.metadata.headers.get("location") else {
      return;
    };
    let Ok(next_url) = current_url.join(location) else {
      return;
    };
    current_url = next_url;
  }
}

/// Downloads the url, following redirects and caching every response along
/// the way. The validators of a cached response are sent so the server can
/// respond with 304 Not Modified, in which case the cached content is used.
/// Returns `None` on a 404.
async fn download_through_cache<TEnvironment: Environment>(
  cache: &HttpCache<TEnvironment>,
  url: &Url,
  cache_mode: RemoteCacheMode,
  downloader: &Downloader<TEnvironment>,
) -> Result<Option<ResolvedFilePathWithBytes>, ResolveUrlOrFilePathError> {
  let mut current_url = url.clone();
  for i in 0..=MAX_REDIRECTS {
    // a redirect may lead back to a part of the chain that the cache mode uses
    if i > 0
      && let Some(cached) = read_cached_chain(cache, &current_url, |metadata| cache.uses_cached(metadata, cache_mode))?
    {
      return Ok(Some(cached));
    }

    let key = cache.cache_item_key(&current_url)?;
    let cached = cache.get(&key)?;
    let cache_validators = match &cached {
      // the validators of a cached redirect aren't useful
      Some(entry) if !entry.metadata.headers.contains_key("location") => CacheValidators {
        etag: entry.metadata.headers.get("etag").map(|s| s.as_str()),
        last_modified: entry.metadata.headers.get("last-modified").map(|s| s.as_str()),
      },
      _ => CacheValidators::default(),
    };

    let Some(result) = downloader
      .download_file_no_redirects(
        &current_url,
        DownloadOptions {
          cache_validators,
          // the cached response is used when this fails
          fail_fast: cached.is_some(),
          ..Default::default()
        },
      )
      .await?
    else {
      return Ok(None);
    };

    if result.not_modified {
      let Some(entry) = cached else {
        return Err(ResolveUrlOrFilePathErrorKind::NotModifiedWithoutCache { url: current_url }.into_box());
      };
      // the cached response stays current with the headers of the 304 response,
      // and the ones about when the original response was received don't apply
      // anymore
      let mut headers = entry.metadata.headers;
      headers.remove("age");
      headers.remove("date");
      headers.extend(result.headers);
      // cache the response and ignore errors
      _ = cache.set(&current_url, headers, &entry.content);
      return Ok(Some(ResolvedFilePathWithBytes {
        source: PathSource::Remote(RemotePathSource { url: current_url }),
        is_first_download: false,
        content: entry.content,
      }));
    }

    // cache the response and ignore errors
    _ = cache.set(&current_url, result.headers.clone(), &result.content);

    // follow redirect
    if let Some(location) = result.headers.get("location") {
      current_url = current_url.join(location)?;
      continue;
    }

    return Ok(Some(ResolvedFilePathWithBytes {
      source: PathSource::Remote(RemotePathSource { url: current_url }),
      is_first_download: true,
      content: result.content,
    }));
  }

  Err(ResolveUrlOrFilePathErrorKind::TooManyRedirects { url: url.clone() }.into_box())
}

pub async fn fetch_file_or_url_bytes(url_or_file_path: &PathSource, downloader: &Downloader<impl Environment>) -> Result<Vec<u8>, ResolveUrlOrFilePathError> {
  let environment = downloader.environment();
  match url_or_file_path {
    PathSource::Remote(path_source) => Ok(downloader.download_file_err_404(&path_source.url, DownloadOptions::default()).await?.1.content),
    PathSource::Local(path_source) => Ok(environment.read_file_bytes(&path_source.path)?),
    PathSource::Npm(_) => Err(ResolveUrlOrFilePathErrorKind::CannotFetchNpmSpecifierBytes.into_box()),
  }
}

pub fn resolve_url_or_file_path_to_path_source(
  url_or_file_path: &str,
  base: &PathSource,
  environment: &impl Environment,
) -> Result<PathSource, ResolveUrlOrFilePathError> {
  if let Some(url) = try_parse_url(url_or_file_path) {
    if url.cannot_be_a_base() {
      // relative url
      if let PathSource::Remote(remote_base) = base {
        let url = remote_base.url.join(url_or_file_path)?;
        return Ok(PathSource::new_remote(url));
      }
    } else {
      // handle file urls (ex. file:///C:/some/folder/file.json)
      if url.scheme() == "file" {
        match url.to_file_path() {
          Ok(file_path) => return Ok(PathSource::new_local(canonicalize_allowed_path(&file_path, base, environment)?)),
          Err(()) => return Err(ResolveUrlOrFilePathErrorKind::FileUrlConversion(url_or_file_path.to_string()).into_box()),
        }
      }
      return Ok(PathSource::new_remote(url));
    }
  } else if let Some(rest) = url_or_file_path.strip_prefix("~/") {
    // handle home directory
    match environment.get_home_dir() {
      Some(home_dir) => {
        let path = if rest.is_empty() {
          home_dir
        } else {
          // a path that's absolute (ex. a UNC path) replaces the home directory
          canonicalize_allowed_path(&home_dir.join(rest), base, environment)?
        };
        return Ok(PathSource::new_local(path));
      }
      None => return Err(ResolveUrlOrFilePathErrorKind::NoHomeDir.into_box()),
    }
  }

  Ok(match base {
    PathSource::Remote(remote_base) => {
      let url = remote_base.url.join(url_or_file_path)?;
      PathSource::new_remote(url)
    }
    PathSource::Local(local_base) => PathSource::new_local(canonicalize_allowed_path(&local_base.path.join(url_or_file_path), base, environment)?),
    PathSource::Npm(_) => return Err(ResolveUrlOrFilePathErrorKind::RelativePathAgainstNpmSpecifier.into_box()),
  })
}

/// Canonicalizes a local path that's resolved against the base, which errors
/// when it's on another machine that the download policy doesn't allow reading
/// without asking the user.
///
/// IMPORTANT: It's checked before it's canonicalized because that reads it.
fn canonicalize_allowed_path(path: &Path, base: &PathSource, environment: &impl Environment) -> Result<CanonicalizedPathBuf, ResolveUrlOrFilePathError> {
  // the path is shown to the user when it needs to be allowed, so it's without the current
  // directory components that don't change where it leads (ex. `/project/./plugin.wasm`)
  let path = path.components().collect::<std::path::PathBuf>();
  let base = base.maybe_local_path().map(|path| path.as_ref());
  let download_policy = environment.download_policy();
  // the user ran dprint, which the editors then allow reading it for (see `store_network_path_allows`)
  if matches!(download_policy, DownloadPolicy::All) {
    environment.add_read_path(path.clone(), base.map(|base: &Path| base.to_path_buf()));
  }
  download_policy.ensure_allows_path(environment, &path, base)?;
  Ok(environment.canonicalize(path)?)
}

fn try_parse_url(url_or_file_path: &str) -> Option<Url> {
  if is_absolute_windows_file_path(url_or_file_path) {
    return None;
  }

  Url::parse(url_or_file_path).ok()
}

fn is_absolute_windows_file_path(value: &str) -> bool {
  let chars = value.chars().collect::<Vec<_>>();
  return is_alpha(&chars, 0) && matches!(chars.get(1), Some(':')) && is_slash(&chars, 2) && !is_slash(&chars, 3);

  fn is_alpha(chars: &[char], index: usize) -> bool {
    chars.get(index).map(|c| c.is_alphabetic()).unwrap_or(false)
  }

  fn is_slash(chars: &[char], index: usize) -> bool {
    chars.get(index).map(|c| matches!(c, '/' | '\\')).unwrap_or(false)
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use crate::environment::CanonicalizedPathBuf;
  use crate::environment::TestEnvironment;
  use pretty_assertions::assert_eq;

  use super::super::PathSource;
  use super::*;

  #[test]
  fn should_resolve_a_url() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://dprint.dev/test.json", "t".as_bytes());
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let url = "https://dprint.dev/test.json";
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_remote(), true);
      assert_eq!(result.is_first_download, true);
      assert_eq!(result.content, "t".as_bytes());

      // should get a second time from the cache
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_remote(), true);
      assert_eq!(result.is_first_download, false);
      assert_eq!(result.content, "t".as_bytes());
    });
  }

  #[test]
  fn should_resolve_a_relative_path_to_base_url() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://dprint.dev/asdf/test/test.json", "t".as_bytes());
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_remote(Url::parse("https://dprint.dev/asdf/").unwrap());
      let result = resolve_url_or_file_path_to_file_with_cache("test/test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_remote(), true);
      assert_eq!(result.source.unwrap_remote().url.as_str(), "https://dprint.dev/asdf/test/test.json");
      assert_eq!(result.content, "t".as_bytes());
    });
  }

  #[cfg(windows)]
  #[test]
  fn should_resolve_a_file_url_on_windows() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("C:\\test").unwrap();
    environment.write_file("C:\\test\\test.json", "{}").unwrap();
    environment.clone().run_in_runtime(async move {
      use crate::environment::CanonicalizedPathBuf;

      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("V:\\"));
      let result = resolve_url_or_file_path_to_file_with_cache("file://C:/test/test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.source.unwrap_local().path, CanonicalizedPathBuf::new_for_testing("C:\\test\\test.json"));
    });
  }

  #[cfg(unix)]
  #[test]
  fn should_resolve_a_file_url_on_unix() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/test").unwrap();
    environment.write_file("/test/test.json", "{}").unwrap();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let result = resolve_url_or_file_path_to_file_with_cache("file:///test/test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.source.unwrap_local().path, CanonicalizedPathBuf::new_for_testing("/test/test.json"));
    });
  }

  #[cfg(windows)]
  #[test]
  fn should_resolve_an_absolute_path_on_windows() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("C:\\test").unwrap();
    environment.write_file("C:\\test\\test.json", "{}").unwrap();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("V:\\"));
      let result = resolve_url_or_file_path_to_file_with_cache("C:\\test\\test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.source.unwrap_local().path, CanonicalizedPathBuf::new_for_testing("C:\\test\\test.json"));
    });
  }

  #[cfg(windows)]
  #[test]
  fn should_resolve_an_absolute_path_on_windows_using_forward_slashes() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("C:\\test").unwrap();
    environment.write_file("C:\\test\\test.json", "{}").unwrap();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("V:\\"));
      let result = resolve_url_or_file_path_to_file_with_cache("C:/test/test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.source.unwrap_local().path, CanonicalizedPathBuf::new_for_testing("C:\\test\\test.json"));
    });
  }

  #[test]
  fn should_resolve_a_relative_file_path() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/test").unwrap();
    environment.write_file("/test/test.json", "{}").unwrap();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let result = resolve_url_or_file_path_to_file_with_cache("test/test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.source.unwrap_local().path, CanonicalizedPathBuf::new_for_testing("/test/test.json"));
    });
  }

  #[test]
  fn should_resolve_a_file_path_relative_to_base_path() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/other/test").unwrap();
    environment.write_file("/other/test/test.json", "{}").unwrap();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/other"));
      let result = resolve_url_or_file_path_to_file_with_cache("test/test.json", &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.source.is_local(), true);
      assert_eq!(
        result.source.unwrap_local().path,
        CanonicalizedPathBuf::new_for_testing("/other/test/test.json")
      );
    });
  }

  #[test]
  fn should_error_when_url_cannot_be_resolved() {
    let environment = TestEnvironment::new();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/other"));
      let err = resolve_url_or_file_path_to_file_with_cache(
        "https://dprint.dev/test.json",
        &base,
        RemoteCacheMode::Use,
        &Downloader::for_testing(&environment),
      )
      .await
      .err()
      .unwrap();
      assert_eq!(err.to_string(), "Error downloading https://dprint.dev/test.json - 404 Not Found");
    });
  }

  #[test]
  fn should_resolve_url_using_redirected_url() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://cdn.example.com/v1/plugin.json", "content".as_bytes());
    environment.add_remote_file_redirect("https://example.com/plugin.json", "https://cdn.example.com/v1/plugin.json");
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let result = resolve_url_or_file_path_to_file_with_cache(
        "https://example.com/plugin.json",
        &base,
        RemoteCacheMode::Use,
        &Downloader::for_testing(&environment),
      )
      .await
      .unwrap();
      assert_eq!(result.source.is_remote(), true);
      assert_eq!(result.is_first_download, true);
      assert_eq!(result.content, "content".as_bytes());
      // the resolved path source should use the redirected URL
      assert_eq!(
        result.source,
        PathSource::new_remote(Url::parse("https://cdn.example.com/v1/plugin.json").unwrap())
      );
      // relative paths should resolve against the redirected URL
      let relative_result = resolve_url_or_file_path_to_path_source("downloads/plugin.zip", &result.source.parent(), &environment).unwrap();
      assert_eq!(
        relative_result,
        PathSource::new_remote(Url::parse("https://cdn.example.com/v1/downloads/plugin.zip").unwrap())
      );

      // should get from cache on second request and still have correct redirect URL
      let result2 = resolve_url_or_file_path_to_file_with_cache(
        "https://example.com/plugin.json",
        &base,
        RemoteCacheMode::Use,
        &Downloader::for_testing(&environment),
      )
      .await
      .unwrap();
      assert_eq!(result2.is_first_download, false);
      assert_eq!(
        result2.source,
        PathSource::new_remote(Url::parse("https://cdn.example.com/v1/plugin.json").unwrap())
      );
    });
  }

  #[test]
  fn should_use_cached_response_while_fresh_then_check_server() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v1", &[("etag", "\"abc\""), ("cache-control", "max-age=300")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.is_first_download, true);
      assert_eq!(result.content, b"v1");
      assert_eq!(
        environment.take_remote_file_options(url).unwrap(),
        "DownloadOptions { auth: None, proxy: Environment, cache_validators: CacheValidators { etag: None, last_modified: None }, fail_fast: false, https_only: false, max_size: None }"
      );

      // fresh, so the server isn't asked
      environment.set_fs_time(1_299);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.is_first_download, false);
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 1);

      // stale, so the server is asked with the validators and says it's unchanged
      environment.set_fs_time(1_300);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.is_first_download, false);
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 2);
      assert_eq!(
        environment.take_remote_file_options(url).unwrap(),
        "DownloadOptions { auth: None, proxy: Environment, cache_validators: CacheValidators { etag: Some(\"\\\"abc\\\"\"), last_modified: None }, fail_fast: true, https_only: false, max_size: None }"
      );

      // the unchanged response is fresh again
      environment.set_fs_time(1_599);
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 2);

      // then the file changes
      environment.set_fs_time(1_600);
      environment.add_remote_file_with_headers(url, b"v2", &[("etag", "\"def\""), ("cache-control", "max-age=300")]);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.is_first_download, true);
      assert_eq!(result.content, b"v2");
      assert_eq!(environment.remote_file_request_count(url), 3);
      assert!(environment.take_stderr_messages().is_empty());
    });
  }

  #[test]
  fn should_check_server_for_response_cached_without_time_by_older_version() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v2", &[("etag", "\"v2\"")]);
    environment.clone().run_in_runtime(async move {
      let cache = HttpCache::new(environment.clone(), environment.get_cache_dir().join("remote"));
      let parsed_url = Url::parse(url).unwrap();
      cache
        .set_for_testing(
          &parsed_url,
          b"v1",
          crate::cache::SerializedCachedUrlMetadata {
            headers: [("etag".to_string(), "\"v1\"".to_string())].into_iter().collect(),
            url: url.to_string(),
            time: None,
          },
        )
        .unwrap();

      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(result.is_first_download, true);
      assert_eq!(
        environment.take_remote_file_options(url).unwrap(),
        "DownloadOptions { auth: None, proxy: Environment, cache_validators: CacheValidators { etag: Some(\"\\\"v1\\\"\"), last_modified: None }, fail_fast: true, https_only: false, max_size: None }"
      );

      // now it has a time
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 1);
    });
  }

  #[test]
  fn should_not_keep_age_of_original_response_after_not_modified() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v1", &[("etag", "\"abc\""), ("cache-control", "max-age=300"), ("age", "250")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();

      // stale after 50 seconds because of the age, then the server says it's unchanged without an age
      environment.set_fs_time(1_050);
      environment.add_remote_file_with_headers(url, b"v1", &[("etag", "\"abc\""), ("cache-control", "max-age=300")]);
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 2);

      // so it's fresh for the full max age now
      environment.set_fs_time(1_349);
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 2);
      environment.set_fs_time(1_350);
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 3);
    });
  }

  #[test]
  fn should_check_server_after_default_max_age_without_caching_headers() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file(url, b"v1");
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      environment.add_remote_file(url, b"v2");

      environment.set_fs_time(1_000 + crate::cache::DEFAULT_MAX_AGE.as_secs() - 1);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 1);

      environment.set_fs_time(1_000 + crate::cache::DEFAULT_MAX_AGE.as_secs());
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(result.is_first_download, true);
      assert_eq!(environment.remote_file_request_count(url), 2);
    });
  }

  #[test]
  fn should_use_stale_cached_response_when_server_fails() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v1", &[("cache-control", "no-cache")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();

      environment.add_remote_file_error(url, "connection refused");
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(result.is_first_download, false);
      assert_eq!(
        environment.take_stderr_messages(),
        vec![format!(
          "{} Failed checking for a newer version of https://dprint.dev/config.json, so using the cached one.\n    connection refused",
          colors::yellow("Warning")
        )]
      );

      // no-cache means it's checked on every run
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 3);
      assert_eq!(environment.take_stderr_messages().len(), 1);

      // a 404 is an answer rather than a failure though
      environment.remove_remote_file(url);
      let err = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .err()
        .unwrap();
      assert_eq!(err.to_string(), "Error downloading https://dprint.dev/config.json - 404 Not Found");
    });
  }

  #[test]
  fn should_defer_next_check_after_failing_to_reach_server() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v1", &[("cache-control", "max-age=300")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();

      // stale and offline
      environment.set_fs_time(1_300);
      environment.add_remote_file_error(url, "dns error");
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 2);
      assert_eq!(environment.take_stderr_messages().len(), 1);

      // not checked again until it's stale again
      environment.set_fs_time(1_599);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 2);
      assert!(environment.take_stderr_messages().is_empty());

      // back online with a new version
      environment.set_fs_time(1_600);
      environment.add_remote_file_with_headers(url, b"v2", &[("cache-control", "max-age=300")]);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(environment.remote_file_request_count(url), 3);
      assert!(environment.take_stderr_messages().is_empty());
    });
  }

  #[test]
  fn should_not_defer_next_check_when_downloading_needs_to_be_allowed() {
    let environment = TestEnvironment::new();
    let url = "https://example.com/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v1", &[("cache-control", "max-age=300")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      // ex. the cli downloaded it
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();

      // stale in an editor, which doesn't trust the domain, so the cached one is used
      environment.set_fs_time(1_300);
      environment.add_remote_file_with_headers(url, b"v2", &[("cache-control", "max-age=300")]);
      environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 1);
      assert!(environment.take_stderr_messages().is_empty());

      // and the cli still checks for a newer one
      environment.set_download_policy(crate::utils::DownloadPolicy::All);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(environment.remote_file_request_count(url), 2);
    });
  }

  #[test]
  fn should_only_download_once_since_the_time_when_reloading_since_it() {
    // ex. `dprint lsp --reload`, which downloads each remote file once until it's reset
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(url, b"v1", &[("cache-control", "max-age=300")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      environment.set_fs_time(1_001);
      let mode = RemoteCacheMode::ReceivedSince {
        since_secs: 1_001,
        reload: true,
      };
      // fresh, but received before the time
      for _ in 0..2 {
        resolve_url_or_file_path_to_file_with_cache(url, &base, mode, &Downloader::for_testing(&environment))
          .await
          .unwrap();
        assert_eq!(environment.remote_file_request_count(url), 2);
      }
    });
  }

  #[test]
  fn should_check_server_when_reloading() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_with_headers(
      url,
      b"v1",
      &[("last-modified", "Sun, 06 Nov 1994 08:49:37 GMT"), ("cache-control", "max-age=300")],
    );
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();

      // fresh, but reloading asks the server anyway, which says it's unchanged
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Reload, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(result.is_first_download, false);
      assert_eq!(environment.remote_file_request_count(url), 2);
      assert_eq!(
        environment.take_remote_file_options(url).unwrap(),
        "DownloadOptions { auth: None, proxy: Environment, cache_validators: CacheValidators { etag: None, last_modified: Some(\"Sun, 06 Nov 1994 08:49:37 GMT\") }, fail_fast: true, https_only: false, max_size: None }"
      );

      // changed
      environment.add_remote_file_with_headers(
        url,
        b"v2",
        &[("last-modified", "Mon, 07 Nov 1994 08:49:37 GMT"), ("cache-control", "max-age=300")],
      );
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Reload, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(result.is_first_download, true);
      assert_eq!(environment.remote_file_request_count(url), 3);

      // not reloading uses it while fresh
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(environment.remote_file_request_count(url), 3);
    });
  }

  #[test]
  fn should_check_server_via_original_url_when_redirect_target_is_stale() {
    let environment = TestEnvironment::new();
    let url = "https://example.com/config.json";
    let first_target = "https://cdn.example.com/signed-1/config.json";
    let second_target = "https://cdn.example.com/signed-2/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_redirect(url, first_target);
    // the redirect stays fresh for longer than its target
    environment.add_remote_file_with_headers(first_target, b"v1", &[("cache-control", "max-age=100")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(result.source.unwrap_remote().url.as_str(), first_target);

      // all fresh
      environment.set_fs_time(1_099);
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 1);
      assert_eq!(environment.remote_file_request_count(first_target), 1);

      // the target is stale, so the chain is requested again from the start
      // and the first target isn't requested directly
      environment.set_fs_time(1_100);
      environment.add_remote_file_redirect(url, second_target);
      environment.add_remote_file_with_headers(second_target, b"v2", &[("cache-control", "max-age=100")]);
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v2");
      assert_eq!(result.is_first_download, true);
      assert_eq!(result.source.unwrap_remote().url.as_str(), second_target);
      assert_eq!(environment.remote_file_request_count(url), 2);
      assert_eq!(environment.remote_file_request_count(first_target), 1);
      assert_eq!(environment.remote_file_request_count(second_target), 1);

      // the new chain is fresh
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(environment.remote_file_request_count(url), 2);
    });
  }

  #[test]
  fn should_not_request_fresh_redirect_target_when_only_redirect_is_stale() {
    let environment = TestEnvironment::new();
    let url = "https://example.com/config.json";
    let target = "https://cdn.example.com/config.json";
    environment.set_fs_time(1_000);
    environment.add_remote_file_redirect(url, target);
    environment.add_remote_file_with_headers(target, b"v1", &[("cache-control", "max-age=31536000")]);
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
      resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();

      // the redirect has the default max age
      environment.set_fs_time(1_000 + crate::cache::DEFAULT_MAX_AGE.as_secs());
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(result.is_first_download, false);
      assert_eq!(environment.remote_file_request_count(url), 2);
      assert_eq!(environment.remote_file_request_count(target), 1);

      // reloading checks the target too
      let result = resolve_url_or_file_path_to_file_with_cache(url, &base, RemoteCacheMode::Reload, &Downloader::for_testing(&environment))
        .await
        .unwrap();
      assert_eq!(result.content, b"v1");
      assert_eq!(environment.remote_file_request_count(url), 3);
      assert_eq!(environment.remote_file_request_count(target), 2);
    });
  }

  #[test]
  fn should_get_if_absolute_windows_file_path() {
    assert!(is_absolute_windows_file_path("C:/test"));
    assert!(is_absolute_windows_file_path("C:\\test"));
    assert!(!is_absolute_windows_file_path("C://test"));
    assert!(!is_absolute_windows_file_path("C:\\\\test"));
  }

  #[test]
  fn should_resolve_home_dir() {
    let environment = TestEnvironment::new();
    environment.clone().run_in_runtime(async move {
      let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/other"));
      let cases = [
        ("~/file.json", "/home/file.json"),
        ("~/other/file.json", "/home/other/file.json"),
        ("~/a/file.json", "/home/a/file.json"),
      ];
      for (input, expected) in cases {
        environment.mk_dir_all(Path::new(expected).parent().unwrap()).unwrap();
        environment.write_file(expected, "").unwrap();
        let result = resolve_url_or_file_path_to_file_with_cache(input, &base, RemoteCacheMode::Use, &Downloader::for_testing(&environment))
          .await
          .unwrap();
        assert_eq!(result.source.is_local(), true);
        assert_eq!(result.source.unwrap_local().path, CanonicalizedPathBuf::new_for_testing(expected));
      }
    });
  }

  #[cfg(windows)]
  #[test]
  fn should_not_read_from_another_machine_without_it_being_allowed() {
    let environment = TestEnvironment::new();
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let base = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/project"));
    for specifier in [
      r"\\server\share\plugin.wasm",
      r"\\.\UNC\server\share\plugin.wasm",
      r"\\?\GLOBALROOT\Device\Mup\server\share\plugin.wasm",
      "file://server/share/plugin.wasm",
      // an absolute path replaces the home directory
      r"~/\\server\share\plugin.wasm",
    ] {
      let Err(err) = resolve_url_or_file_path_to_path_source(specifier, &base, &environment) else {
        panic!("expected an error for {}", specifier);
      };
      assert!(err.as_untrusted_download().is_some(), "{}: {:#}", specifier, err);
    }
  }
}
