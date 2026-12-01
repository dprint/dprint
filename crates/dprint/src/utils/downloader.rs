use std::borrow::Cow;
use std::sync::Arc;

use dprint_core::async_runtime::async_trait;
use url::Url;

use super::AllowedHosts;
use super::DownloadError;
use super::DownloadErrorKind;
use crate::env_settings::EnvSettings;
use crate::environment::DownloadOptions;
use crate::environment::DownloadProxy;
use crate::environment::DownloadedFile;
use crate::environment::Environment;

/// Downloads files while following redirects.
#[async_trait(?Send)]
pub trait FileDownloader {
  /// Downloads a file without following redirects. Returns the raw response
  /// headers and content. A redirect response will have a `location` header
  /// and empty content.
  async fn download_file_no_redirects(&self, url: &Url, options: DownloadOptions<'_>) -> Result<Option<DownloadedFile>, DownloadError>;

  /// Downloads a file, following redirects, and returns `None` on 404.
  async fn download_file<'a>(&self, url: &'a Url, options: DownloadOptions<'_>) -> Result<(Cow<'a, Url>, Option<DownloadedFile>), DownloadError> {
    let original_origin = (url.scheme().to_string(), url.host_str().map(|h| h.to_string()), url.port_or_known_default());
    let mut current_url = Cow::Borrowed(url);
    let mut current_options = options;
    for _ in 0..=10 {
      let result = match self.download_file_no_redirects(&current_url, current_options).await? {
        Some(r) => r,
        None => return Ok((current_url, None)),
      };
      if let Some(location) = result.headers.get("location") {
        current_url = Cow::Owned(current_url.join(location)?);
        // drop the auth on a cross-origin redirect
        let new_origin = (
          current_url.scheme().to_string(),
          current_url.host_str().map(|h| h.to_string()),
          current_url.port_or_known_default(),
        );
        if new_origin != original_origin {
          current_options.auth = None;
        }
        continue;
      }
      return Ok((current_url, Some(result)));
    }
    Err(DownloadErrorKind::TooManyRedirects { url: url.clone() }.into_box())
  }

  /// Downloads a file, following redirects, and errors when not found.
  async fn download_file_err_404<'a>(&self, url: &'a Url, options: DownloadOptions<'_>) -> Result<(Cow<'a, Url>, DownloadedFile), DownloadError> {
    match self.download_file(url, options).await {
      Ok((url, Some(value))) => Ok((url, value)),
      Ok((url, None)) => Err(DownloadErrorKind::NotFound { url: url.into_owned() }.into_box()),
      Err(err) => Err(err),
    }
  }
}

/// Sends the requests that are allowed (see `AllowedHosts` and `DownloadPolicy`).
///
/// This is cheap to clone and created once, then passed to whatever downloads.
#[derive(Clone)]
pub struct Downloader<TEnvironment: Environment> {
  environment: TEnvironment,
  env_settings: Arc<EnvSettings>,
}

impl<TEnvironment: Environment> Downloader<TEnvironment> {
  pub fn new(environment: TEnvironment, env_settings: Arc<EnvSettings>) -> Self {
    Self { environment, env_settings }
  }

  /// Creates a downloader with the current environment variables.
  #[cfg(test)]
  pub fn for_testing(environment: &TEnvironment) -> Self {
    Self::new(environment.clone(), EnvSettings::for_testing(environment))
  }

  pub fn environment(&self) -> &TEnvironment {
    &self.environment
  }

  pub fn allowed_hosts(&self) -> &AllowedHosts {
    &self.env_settings.allowed_hosts.value
  }

  /// Resolves what would be sent or errors when that's not allowed.
  fn resolve_request<'b>(&self, url: &'b Url, options: DownloadOptions<'b>) -> Result<AllowedRequest<'b>, DownloadError> {
    let allowed_hosts = match self.allowed_hosts() {
      AllowedHosts::Any if options.https_only => &AllowedHosts::AnyHttps,
      // these already only allow https
      allowed_hosts => allowed_hosts,
    };
    // before the download policy so there's nothing to ask about when it's not allowed
    allowed_hosts.ensure_allows_download(url, options.proxy)?;
    self.environment.download_policy().ensure_allows_download(url, options.proxy)?;
    let proxy = self.resolve_proxy(url, options.proxy);
    // IMPORTANT: Check what the request is really sent through, whichever setting
    // it's from, because that's what's connected to.
    if let Some(proxy) = &proxy {
      allowed_hosts.ensure_allows_proxy(url, proxy)?;
    }
    Ok(AllowedRequest { url, options, proxy })
  }

  /// Gets the proxy to request the url through, if any.
  fn resolve_proxy(&self, url: &Url, proxy: DownloadProxy<'_>) -> Option<String> {
    let proxies = &self.env_settings.proxies;
    let proxy = match proxy {
      DownloadProxy::Environment => proxies.for_url(url),
      DownloadProxy::Url(proxy) | DownloadProxy::Npmrc { url: proxy, .. } => Some(proxy),
      DownloadProxy::Direct => None,
    };
    let proxy = proxy.filter(|_| !url.host_str().is_some_and(|host| proxies.no_proxy.contains(host)));
    proxy.map(|proxy| proxy.to_string())
  }
}

#[async_trait(?Send)]
impl<TEnvironment: Environment> FileDownloader for Downloader<TEnvironment> {
  async fn download_file_no_redirects(&self, url: &Url, options: DownloadOptions<'_>) -> Result<Option<DownloadedFile>, DownloadError> {
    let request = self.resolve_request(url, options)?;
    self.environment.send_request(&request).await
  }
}

/// A request that was checked to be allowed.
///
/// IMPORTANT: Only `Downloader` should be able to create this, because the
/// environment sends whatever it's given without checking it.
pub struct AllowedRequest<'a> {
  url: &'a Url,
  options: DownloadOptions<'a>,
  proxy: Option<String>,
}

impl<'a> AllowedRequest<'a> {
  #[cfg(test)]
  pub fn new_for_testing(url: &'a Url, options: DownloadOptions<'a>, proxy: Option<String>) -> Self {
    Self { url, options, proxy }
  }

  pub fn url(&self) -> &'a Url {
    self.url
  }

  pub fn options(&self) -> DownloadOptions<'a> {
    self.options
  }

  /// What the request is sent through, if anything.
  pub fn proxy(&self) -> Option<&str> {
    self.proxy.as_deref()
  }
}

#[cfg(test)]
mod test {
  use pretty_assertions::assert_eq;

  use super::*;
  use crate::environment::TestEnvironment;
  use crate::utils::DownloadPolicy;
  use crate::utils::NpmrcProxy;

  const URL: &str = "https://example.com/file";
  const PROXY: &str = "http://user:pass@proxy.example:8080";
  const PROXY_ERROR: &str = "is not allowed because the host of its proxy (proxy.example) is not in DPRINT_ALLOWED_HOSTS.";

  #[test]
  fn resolves_proxy() {
    let environment = TestEnvironment::new();
    environment.set_env_var("HTTP_PROXY", Some("http-proxy:1"));
    environment.set_env_var("https_proxy", Some("https-proxy:1"));
    environment.set_env_var("NO_PROXY", Some("dprint.dev"));
    let resolve = |url: &str, proxy: DownloadProxy<'_>| Downloader::for_testing(&environment).resolve_proxy(&url.parse().unwrap(), proxy);
    let some = |proxy: &str| Some(proxy.to_string());
    assert_eq!(resolve("http://example.com", DownloadProxy::Environment), some("http-proxy:1"));
    assert_eq!(resolve("https://example.com", DownloadProxy::Environment), some("https-proxy:1"));
    assert_eq!(resolve("http://dprint.dev", DownloadProxy::Environment), None);

    // a proxy for the request takes the place of the environment's, but
    // not for a host that's excluded from being proxied
    let other_proxy = DownloadProxy::Url("https://other-proxy:8080");
    assert_eq!(resolve("http://example.com", other_proxy), some("https://other-proxy:8080"));
    assert_eq!(resolve("http://dprint.dev", other_proxy), None);

    // a direct request doesn't go through the environment's proxy
    assert_eq!(resolve("http://example.com", DownloadProxy::Direct), None);

    // the upper case variable is preferred
    environment.set_env_var("HTTPS_PROXY", Some("upper:1"));
    assert_eq!(resolve("https://example.com", DownloadProxy::Environment), some("upper:1"));
    environment.set_env_var("HTTPS_PROXY", Some(""));
    assert_eq!(resolve("https://example.com", DownloadProxy::Environment), None);
  }

  #[test]
  fn checks_url() {
    let environment = new_environment();
    environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("other.com"));
    assert_not_sent(&environment, DownloadOptions::default(), "example.com is not in DPRINT_ALLOWED_HOSTS.");
    environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com"));
    assert_sent(&environment, DownloadOptions::default(), None);
  }

  #[test]
  fn checks_proxy_of_request() {
    let environment = new_environment();
    let source = NpmrcProxy {
      npmrc_path: "/.npmrc".to_string(),
      setting: PROXY.to_string(),
    };
    for proxy in [DownloadProxy::Url(PROXY), DownloadProxy::Npmrc { url: PROXY, source: &source }] {
      let options = DownloadOptions { proxy, ..Default::default() };
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com"));
      assert_not_sent(&environment, options, PROXY_ERROR);
      // and the host of the url still needs to be allowed
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("proxy.example"));
      assert_not_sent(&environment, options, "example.com is not in DPRINT_ALLOWED_HOSTS.");
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com,proxy.example"));
      assert_sent(&environment, options, Some(PROXY));
    }
  }

  #[test]
  fn checks_proxy_of_environment() {
    for name in ["HTTPS_PROXY", "https_proxy"] {
      let environment = new_environment();
      environment.set_env_var(name, Some(PROXY));
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com"));
      assert_not_sent(&environment, DownloadOptions::default(), PROXY_ERROR);
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com,proxy.example"));
      assert_sent(&environment, DownloadOptions::default(), Some(PROXY));
      // one that isn't used doesn't need to be allowed
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com"));
      environment.set_env_var("NO_PROXY", Some("example.com"));
      assert_sent(&environment, DownloadOptions::default(), None);
      environment.set_env_var("NO_PROXY", None);
      let direct = DownloadOptions {
        proxy: DownloadProxy::Direct,
        ..Default::default()
      };
      assert_sent(&environment, direct, None);
    }
  }

  #[test]
  fn checks_https_only() {
    let environment = new_environment();
    environment.add_remote_file_bytes("http://example.com/file", Vec::new());
    let https_only = DownloadOptions {
      https_only: true,
      ..Default::default()
    };
    let download = |url: &str, options: DownloadOptions<'_>| download(&environment, url, options);
    assert!(download("http://example.com/file", DownloadOptions::default()).is_ok());
    assert!(download(URL, https_only).is_ok());
    assert!(download("http://example.com/file", https_only).unwrap_err().is_host_not_allowed());
    // the allowed hosts still apply
    for (value, expected) in [("example.com", true), ("*", true), ("other.com", false), (",", false)] {
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some(value));
      assert_eq!(download(URL, https_only).is_ok(), expected, "{}", value);
      assert!(download("http://example.com/file", https_only).is_err(), "{}", value);
    }
  }

  #[test]
  fn checks_redirects() {
    let environment = new_environment();
    environment.add_remote_file_redirect("https://example.com/redirect", "https://other.com/file");
    environment.add_remote_file_bytes("https://other.com/file", Vec::new());
    environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com"));
    let err = download(&environment, "https://example.com/redirect", DownloadOptions::default()).unwrap_err();
    assert!(err.is_host_not_allowed());
    assert_eq!(environment.remote_file_request_count("https://other.com/file"), 0);
  }

  #[test]
  fn checks_each_redirect() {
    const OTHER_URL: &str = "https://other.com/file";
    const HTTP_URL: &str = "http://example.com/file";
    const NOT_IN_HOSTS: &str = "other.com is not in DPRINT_ALLOWED_HOSTS.";
    let default = DownloadOptions::default();
    let https_only = DownloadOptions { https_only: true, ..default };
    let through_proxy = DownloadOptions {
      proxy: DownloadProxy::Url(PROXY),
      ..default
    };
    let check = |location: &str, allowed_hosts: &str, no_proxy: Option<&str>, options: DownloadOptions<'_>, expected: Option<&str>| {
      let start = "https://example.com/redirect";
      let target = Url::parse(start).unwrap().join(location).unwrap();
      let environment = TestEnvironment::new();
      environment.add_remote_file_redirect(start, location);
      environment.add_remote_file_bytes(target.as_str(), Vec::new());
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some(allowed_hosts));
      environment.set_env_var("NO_PROXY", no_proxy);
      environment.set_env_var("HTTPS_PROXY", no_proxy.map(|_| PROXY));
      let context = format!("{} {}", location, allowed_hosts);
      match (download(&environment, start, options), expected) {
        (Ok(()), None) => {}
        (Err(err), Some(message)) => {
          assert!(err.is_host_not_allowed(), "{}", context);
          assert!(err.to_string().ends_with(message), "{}: {}", context, err);
        }
        (result, _) => panic!("{}: {:?}", context, result),
      }
      assert_eq!(environment.remote_file_request_count(start), 1, "{}", context);
      assert_eq!(
        environment.remote_file_request_count(target.as_str()),
        expected.is_none() as usize,
        "{}",
        context
      );
    };

    for location in ["/file", "//example.com/file", "https://example.com:8443/file"] {
      check(location, "example.com", None, default, None);
    }
    // including a location that's relative to the scheme and ones that look like they have the host
    for location in [
      OTHER_URL,
      "//other.com/file",
      "https://example.com@other.com/file",
      "https://other.com/file#@example.com",
    ] {
      check(location, "example.com", None, default, Some(NOT_IN_HOSTS));
      check(location, "example.com,other.com", None, default, None);
    }
    // not https
    check(HTTP_URL, "example.com", None, default, Some("DPRINT_ALLOWED_HOSTS only allows https urls."));
    check(HTTP_URL, "", None, https_only, Some("it is not an https url."));
    check(HTTP_URL, "", None, default, None);
    // only what's redirected to goes through the environment's proxy
    check(OTHER_URL, "example.com,other.com", Some("example.com"), default, Some(PROXY_ERROR));
    check(OTHER_URL, "example.com,other.com,proxy.example", Some("example.com"), default, None);
    check(OTHER_URL, "example.com,other.com", Some("example.com,other.com"), default, None);
    // the request's proxy
    check(OTHER_URL, "example.com,proxy.example", None, through_proxy, Some(NOT_IN_HOSTS));
    check(OTHER_URL, "example.com,other.com,proxy.example", None, through_proxy, None);
  }

  #[test]
  fn checks_download_policy() {
    let environment = new_environment();
    environment.set_download_policy(DownloadPolicy::for_editor(&environment));
    let err = download(&environment, URL, DownloadOptions::default()).unwrap_err();
    assert!(err.as_untrusted_download().is_some());
    assert_eq!(environment.remote_file_request_count(URL), 0);
    // there's nothing to ask about when it's not an allowed host
    environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("other.com"));
    let err = download(&environment, URL, DownloadOptions::default()).unwrap_err();
    assert!(err.is_host_not_allowed());
    assert!(err.as_untrusted_download().is_none());
  }

  fn new_environment() -> TestEnvironment {
    let environment = TestEnvironment::new();
    environment.add_remote_file_bytes(URL, Vec::new());
    environment
  }

  #[track_caller]
  fn assert_sent(environment: &TestEnvironment, options: DownloadOptions<'_>, proxy: Option<&str>) {
    let count = environment.remote_file_request_count(URL);
    download(environment, URL, options).unwrap();
    assert_eq!(environment.remote_file_request_count(URL), count + 1);
    assert_eq!(environment.take_remote_file_resolved_proxy(URL).as_deref(), proxy);
  }

  #[track_caller]
  fn assert_not_sent(environment: &TestEnvironment, options: DownloadOptions<'_>, message: &str) {
    let count = environment.remote_file_request_count(URL);
    let err = download(environment, URL, options).unwrap_err();
    assert!(err.is_host_not_allowed());
    assert!(err.to_string().ends_with(message), "{}", err);
    assert!(!err.to_string().contains("pass"), "{}", err);
    assert_eq!(environment.remote_file_request_count(URL), count);
  }

  fn download(environment: &TestEnvironment, url: &str, options: DownloadOptions<'_>) -> Result<(), DownloadError> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let url = Url::parse(url).unwrap();
    runtime.block_on(Downloader::for_testing(environment).download_file(&url, options)).map(|_| ())
  }
}
