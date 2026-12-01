use std::ffi::OsString;

use url::Url;

use super::NoProxy;

/// The proxies from the environment variables.
#[derive(Debug, Clone)]
pub struct EnvProxies {
  http: Option<String>,
  https: Option<String>,
  pub no_proxy: NoProxy,
}

impl EnvProxies {
  pub fn new(env_var: impl Fn(&str) -> Option<OsString>) -> Self {
    // the upper case name is preferred and what's not unicode is ignored
    let read = |name: &str| {
      let read = |name: String| env_var(&name)?.into_string().ok();
      read(name.to_uppercase()).or_else(|| read(name.to_lowercase()))
    };
    Self {
      http: read("HTTP_PROXY").filter(|value| !value.is_empty()),
      https: read("HTTPS_PROXY").filter(|value| !value.is_empty()),
      no_proxy: NoProxy::from_string(&read("NO_PROXY").unwrap_or_default()),
    }
  }

  /// Gets the proxy for the scheme of the url, which doesn't consider `no_proxy`.
  pub fn for_url(&self, url: &Url) -> Option<&str> {
    match url.scheme() {
      "http" => self.http.as_deref(),
      "https" => self.https.as_deref(),
      _ => None,
    }
  }
}
