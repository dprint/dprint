use anyhow::Result;
use url::Url;

use super::HostPattern;
use super::get_proxy_url;
use crate::environment::DownloadOptions;
use crate::environment::DownloadProxy;
use crate::environment::Environment;
use crate::environment::HostRestriction;

pub const ALLOWED_HOSTS_ENV_VAR_NAME: &str = "DPRINT_ALLOWED_HOSTS";

/// The hosts that dprint may connect to, which is any host when the
/// `DPRINT_ALLOWED_HOSTS` environment variable isn't set. The environment
/// enforces it for every request it sends.
///
/// IMPORTANT: This only ever limits what's downloaded. It must never allow what
/// something else doesn't (ex. `DownloadPolicy`), because the environment may be
/// from the project (see `AutoDownloadDomains::from_settings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedHosts {
  /// Any url.
  Any,
  /// Any https url, regardless of `DPRINT_ALLOWED_HOSTS`.
  AnyHttps,
  /// Only https urls with a host that matches.
  Listed(Vec<HostPattern>),
}

impl AllowedHosts {
  #[cfg(test)]
  pub fn any() -> Self {
    AllowedHosts::Any
  }

  pub fn from_env(environment: &impl Environment) -> Self {
    Self::parse_env(environment).0
  }

  /// Gets the hosts that a request with the options may connect to.
  pub fn for_download(environment: &impl Environment, options: &DownloadOptions<'_>) -> Self {
    match options.host_restriction {
      HostRestriction::AllowedHosts => Self::from_env(environment),
      HostRestriction::AnyHttps => AllowedHosts::AnyHttps,
    }
  }

  /// Gets the hosts along with the values that aren't valid, which match nothing.
  fn parse_env(environment: &impl Environment) -> (Self, Vec<String>) {
    let Some(text) = environment.env_var(ALLOWED_HOSTS_ENV_VAR_NAME).filter(|value| !value.is_empty()) else {
      return (AllowedHosts::Any, Vec::new());
    };
    let mut hosts = Vec::new();
    let mut invalid_values = Vec::new();
    for value in text.to_string_lossy().split(',').map(|value| value.trim()) {
      match HostPattern::parse(value) {
        Some(host) => hosts.push(host),
        None if value == "*" => hosts.push(HostPattern::Any),
        None if value.is_empty() => {}
        None => invalid_values.push(value.to_string()),
      }
    }
    (AllowedHosts::Listed(hosts), invalid_values)
  }

  /// Errors when a request of the url may not be sent. The proxy from the
  /// environment (ex. `HTTPS_PROXY`) isn't known here, so whatever the request
  /// ends up being sent through is checked with `ensure_allows_proxy`.
  pub fn ensure_allows_download(&self, url: &Url, proxy: DownloadProxy<'_>) -> Result<(), HostNotAllowedError> {
    self.ensure_allows_url(url)?;
    match proxy {
      DownloadProxy::Url(proxy) | DownloadProxy::Npmrc { url: proxy, .. } => self.ensure_allows_proxy(url, proxy),
      DownloadProxy::Environment | DownloadProxy::Direct => Ok(()),
    }
  }

  /// Errors when the host of the url isn't allowed or it's not https, because
  /// another host could answer for an allowed one over http.
  pub fn ensure_allows_url(&self, url: &Url) -> Result<(), HostNotAllowedError> {
    if matches!(self, AllowedHosts::Any) {
      Ok(())
    } else if matches!(self, AllowedHosts::AnyHttps) {
      if url.scheme() == "https" {
        return Ok(());
      }
      Err(HostNotAllowedError(format!(
        "Downloading {} is not allowed because it is not an https url.",
        display_url(url),
      )))
    } else if !self.allows_host(url) {
      Err(HostNotAllowedError(format!(
        "Downloading {} is not allowed because {} is not in {}.",
        display_url(url),
        url.host_str().unwrap_or("its host"),
        ALLOWED_HOSTS_ENV_VAR_NAME,
      )))
    } else if url.scheme() != "https" {
      Err(HostNotAllowedError(format!(
        "Downloading {} is not allowed because {} only allows https urls.",
        display_url(url),
        ALLOWED_HOSTS_ENV_VAR_NAME,
      )))
    } else {
      Ok(())
    }
  }

  /// Errors when the host of the proxy that the url would be requested through
  /// isn't allowed, because the proxy is what's connected to.
  pub fn ensure_allows_proxy(&self, url: &Url, proxy: &str) -> Result<(), HostNotAllowedError> {
    if matches!(self, AllowedHosts::Any | AllowedHosts::AnyHttps) {
      return Ok(());
    }
    // IMPORTANT: Don't show the text of the proxy because it may have credentials.
    let proxy_url = get_proxy_url(proxy).ok();
    if proxy_url.as_ref().is_some_and(|proxy_url| self.allows_host(proxy_url)) {
      return Ok(());
    }
    Err(HostNotAllowedError(format!(
      "Downloading {} is not allowed because the host of its proxy{} is not in {}.",
      display_url(url),
      match proxy_url.as_ref().and_then(|proxy_url| proxy_url.host_str()) {
        Some(host) => format!(" ({})", host),
        None => String::new(),
      },
      ALLOWED_HOSTS_ENV_VAR_NAME,
    )))
  }

  fn allows_host(&self, url: &Url) -> bool {
    match self {
      AllowedHosts::Any | AllowedHosts::AnyHttps => true,
      AllowedHosts::Listed(hosts) => hosts.iter().any(|pattern| pattern.matches(url)),
    }
  }
}

/// Warns about the values of the environment variable that aren't valid, which
/// is separate from getting the hosts so it's only done once.
pub fn warn_invalid_allowed_hosts(environment: &impl Environment) {
  for value in AllowedHosts::parse_env(environment).1 {
    log_warn!(
      environment,
      "Ignoring invalid value \"{}\" in {}. Expected a comma-separated list of hosts (ex. \"registry.npmjs.org\" or \"*.npmjs.org\" for its subdomains).",
      value,
      ALLOWED_HOSTS_ENV_VAR_NAME,
    );
  }
}

/// The error for a request to a host that's not in `DPRINT_ALLOWED_HOSTS`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct HostNotAllowedError(String);

impl HostNotAllowedError {
  pub fn is_in(err: &anyhow::Error) -> bool {
    err.chain().any(|err| err.is::<HostNotAllowedError>())
  }
}

/// Displays the url without what may be a secret (ex. the query of a signed url
/// that was redirected to).
fn display_url(url: &Url) -> String {
  let mut url = url.clone();
  url.set_query(None);
  url.set_fragment(None);
  _ = url.set_username("");
  _ = url.set_password(None);
  url.to_string()
}

#[cfg(test)]
mod test {
  use pretty_assertions::assert_eq;

  use super::*;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::environment::UrlDownloader;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::plugins::PluginResolverOptions;
  use crate::plugins::PluginSourceReference;
  use crate::test_helpers::create_test_npm_tarball;
  use crate::test_helpers::get_singular_formatted_text;
  use crate::test_helpers::run_test_cli;
  use crate::utils::DownloadPolicy;
  use crate::utils::NpmrcProxy;
  use crate::utils::UntrustedDownloadError;

  const ENV_VAR: &str = ALLOWED_HOSTS_ENV_VAR_NAME;
  const WASM_URL: &str = "https://plugins.dprint.dev/test-plugin.wasm";
  const NPM_PACKUMENT_URL: &str = "https://registry.npmjs.org/test-plugin";
  const CONFIG_URL: &str = "https://example.com/config.json";

  #[test]
  fn should_parse_env_var() {
    use HostPattern::Any;
    let exact = |host: &str| HostPattern::Exact(host.to_string());
    let subdomains = |host: &str| HostPattern::Subdomains(host.to_string());
    let environment = TestEnvironment::new();
    for (value, expected, invalid_values) in [
      (None, None, vec![]),
      (Some(""), None, vec![]),
      (Some("registry.npmjs.org"), Some(vec![exact("registry.npmjs.org")]), vec![]),
      (
        Some("a.com, B.com ,c.com.,"),
        Some(vec![exact("a.com"), exact("b.com"), exact("c.com")]),
        vec![],
      ),
      (
        Some("localhost,127.0.0.1,[::1]"),
        Some(vec![exact("localhost"), exact("127.0.0.1"), exact("[::1]")]),
        vec![],
      ),
      (Some("*"), Some(vec![Any]), vec![]),
      (Some(" * "), Some(vec![Any]), vec![]),
      (Some("*.a.com, *.B.com"), Some(vec![subdomains("a.com"), subdomains("b.com")]), vec![]),
      (Some("a.com,*.a.com,*"), Some(vec![exact("a.com"), subdomains("a.com"), Any]), vec![]),
      // allows nothing
      (Some(","), Some(vec![]), vec![]),
      (Some(" "), Some(vec![]), vec![]),
      (Some("*.,b.com"), Some(vec![exact("b.com")]), vec!["*."]),
      (Some("**"), Some(vec![]), vec!["**"]),
      (Some("*.*"), Some(vec![]), vec!["*.*"]),
      (Some("*.*.a.com"), Some(vec![]), vec!["*.*.a.com"]),
      (Some("*a.com"), Some(vec![]), vec!["*a.com"]),
      (Some("a.*"), Some(vec![]), vec!["a.*"]),
      (Some("a.*.com"), Some(vec![]), vec!["a.*.com"]),
      (Some("a-*.a.com"), Some(vec![]), vec!["a-*.a.com"]),
      (Some(".a.com"), Some(vec![]), vec![".a.com"]),
      (Some("*..a.com"), Some(vec![]), vec!["*..a.com"]),
      (Some("*.127.0.0.1"), Some(vec![]), vec!["*.127.0.0.1"]),
      (Some("*.0.0.1"), Some(vec![]), vec!["*.0.0.1"]),
      (Some("*.[::1]"), Some(vec![]), vec!["*.[::1]"]),
      (Some("https://a.com"), Some(vec![]), vec!["https://a.com"]),
      (Some("a.com:443"), Some(vec![]), vec!["a.com:443"]),
      (Some("*:443"), Some(vec![]), vec!["*:443"]),
      (Some("a.com/path"), Some(vec![]), vec!["a.com/path"]),
    ] {
      environment.set_env_var(ENV_VAR, value);
      assert_eq!(
        AllowedHosts::from_env(&environment),
        expected.map_or(AllowedHosts::Any, AllowedHosts::Listed),
        "{:?}",
        value
      );
      warn_invalid_allowed_hosts(&environment);
      assert_eq!(
        environment.take_stderr_messages(),
        invalid_values.into_iter().map(invalid_value_message).collect::<Vec<_>>(),
        "{:?}",
        value
      );
    }
  }

  #[test]
  fn should_allow_urls() {
    for (value, allowed, not_allowed) in [
      (
        "npmjs.org,127.0.0.1,[::1]",
        vec![
          "https://npmjs.org",
          "https://NPMJS.org./package",
          "https://npmjs.org:8443/package",
          "https://user:pass@npmjs.org/package",
          "https://127.0.0.1/",
          "https://127.1/",
          "https://[::1]/",
        ],
        vec![
          // only the exact host
          ("https://registry.npmjs.org/", "registry.npmjs.org"),
          ("https://notnpmjs.org/", "notnpmjs.org"),
          ("https://npmjs.org.example.com/", "npmjs.org.example.com"),
          ("https://npmjs.org@example.com/", "example.com"),
          ("https://example.com/npmjs.org", "example.com"),
          ("https://org/", "org"),
          ("https://127.0.0.2/", "127.0.0.2"),
          ("http://example.com/", "example.com"),
        ],
      ),
      (
        "*.npmjs.org",
        vec![
          "https://registry.npmjs.org/",
          "https://REGISTRY.npmjs.org./",
          "https://a.b.npmjs.org/",
          "https://npmjs.org.npmjs.org/",
        ],
        vec![
          // only the subdomains
          ("https://npmjs.org/", "npmjs.org"),
          ("https://npmjs.org./", "npmjs.org."),
          ("https://notnpmjs.org/", "notnpmjs.org"),
          ("https://registry.notnpmjs.org/", "registry.notnpmjs.org"),
          ("https://registry.npmjs.org.example.com/", "registry.npmjs.org.example.com"),
          ("https://registry.npmjs.org@example.com/", "example.com"),
        ],
      ),
      (
        "npmjs.org,*.npmjs.org",
        vec!["https://npmjs.org/", "https://registry.npmjs.org/"],
        vec![("https://example.com/", "example.com")],
      ),
      (
        "*",
        vec!["https://npmjs.org/", "https://127.0.0.1/", "https://[::1]/", "https://localhost/"],
        vec![],
      ),
      (",", vec![], vec![("https://npmjs.org/", "npmjs.org")]),
    ] {
      let allowed_hosts = get_allowed_hosts(value);
      for url in allowed {
        assert!(allowed_hosts.ensure_allows_url(&parse(url)).is_ok(), "{} {}", value, url);
        assert!(get_allowed_hosts("").ensure_allows_url(&parse(url)).is_ok(), "{}", url);
      }
      for (url, host) in not_allowed {
        assert_eq!(
          allowed_hosts.ensure_allows_url(&parse(url)).map_err(|err| err.to_string()),
          Err(format!(
            "Downloading {} is not allowed because {} is not in DPRINT_ALLOWED_HOSTS.",
            display_url(&parse(url)),
            host
          )),
          "{} {}",
          value,
          url,
        );
      }
    }
    for (value, url) in [
      ("npmjs.org", "http://npmjs.org/"),
      ("*.npmjs.org", "http://registry.npmjs.org/"),
      ("*", "http://npmjs.org/"),
    ] {
      assert_eq!(
        get_allowed_hosts(value).ensure_allows_url(&parse(url)).err().unwrap().to_string(),
        format!("Downloading {} is not allowed because DPRINT_ALLOWED_HOSTS only allows https urls.", url)
      );
    }
    assert!(get_allowed_hosts("").ensure_allows_url(&parse("http://example.com")).is_ok());
  }

  #[test]
  fn should_not_show_secrets_in_errors() {
    let allowed_hosts = get_allowed_hosts("example.com");
    for url in [
      "https://user:secret@other.com/path?sig=secret#secret",
      "http://user:secret@example.com/path?sig=secret#secret",
    ] {
      let message = allowed_hosts.ensure_allows_url(&parse(url)).err().unwrap().to_string();
      assert!(message.contains("/path is not allowed"), "{}", message);
      assert!(!message.contains("secret") && !message.contains("user"), "{}", message);
    }
    let url = parse("https://user:secret@example.com/path?sig=secret");
    let message = allowed_hosts.ensure_allows_proxy(&url, "http://user:secret@proxy").err().unwrap().to_string();
    assert!(!message.contains("secret") && !message.contains("user"), "{}", message);
  }

  #[test]
  fn should_allow_proxies() {
    let url = parse("https://registry.npmjs.org/package");
    let allowed_hosts = get_allowed_hosts("registry.npmjs.org,proxy.corp,*.proxies.corp,127.0.0.1");
    // how the proxy is connected to doesn't matter because what's sent through it is https
    for proxy in [
      "http://proxy.corp:8080",
      "https://proxy.corp",
      "socks5://proxy.corp:1080",
      "SOCKS://PROXY.corp",
      "proxy.corp:8080",
      "proxy.corp",
      "http://user:p@ss@proxy.corp:8080",
      "http://sub.proxies.corp",
      "socks5://SUB.proxies.corp:1080",
      "http://127.0.0.1:8080",
      "127.0.0.1:8080",
    ] {
      assert!(allowed_hosts.ensure_allows_proxy(&url, proxy).is_ok(), "{}", proxy);
    }
    for (proxy, host) in [
      ("http://proxy.example:8080", Some("proxy.example")),
      ("proxy.example:8080", Some("proxy.example")),
      ("socks5://proxy.example", Some("proxy.example")),
      ("http://proxy.corp.example", Some("proxy.corp.example")),
      ("http://sub.proxy.corp", Some("sub.proxy.corp")),
      ("http://proxies.corp", Some("proxies.corp")),
      // the credentials and path aren't the host
      ("http://proxy.corp@proxy.example", Some("proxy.example")),
      ("http://user:proxy.corp@proxy.example", Some("proxy.example")),
      ("http://proxy.example/proxy.corp", Some("proxy.example")),
      ("http://proxy.example#@proxy.example/proxy.corp", Some("proxy.example")),
      ("http://proxy.example\\.proxy.corp", Some("proxy.example")),
      ("socks5://127.1", Some("127.1")),
      ("ftp://proxy.corp", None),
      ("http://", None),
      ("", None),
    ] {
      let message = allowed_hosts.ensure_allows_proxy(&url, proxy).err().unwrap().to_string();
      let host = host.map(|host| format!(" ({})", host)).unwrap_or_default();
      assert_eq!(
        message,
        format!(
          "Downloading {} is not allowed because the host of its proxy{} is not in DPRINT_ALLOWED_HOSTS.",
          url, host
        ),
        "{}",
        proxy
      );
      assert!(get_allowed_hosts("").ensure_allows_proxy(&url, proxy).is_ok(), "{}", proxy);
      // any host, but it still needs to be one
      assert_eq!(get_allowed_hosts("*").ensure_allows_proxy(&url, proxy).is_ok(), !host.is_empty(), "{}", proxy);
    }
  }

  #[test]
  fn should_only_download_from_allowed_hosts() {
    let environment = with_npm_plugin_environment(&format!(r#""npm:test-plugin@1.0.0", "{}""#, WASM_URL));
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
    // no command is exempt
    for (args, exit_code) in [(vec!["fmt"], 12), (vec!["install"], 12), (vec!["fmt", "--config", CONFIG_URL], 11)] {
      let err = run_test_cli(args, &environment).err().unwrap();
      err.assert_exit_code(exit_code);
      assert!(err.to_string().contains("is not in DPRINT_ALLOWED_HOSTS."), "{}", err.to_string());
    }
    assert_eq!(environment.remote_file_request_count(WASM_URL), 0);
    assert_eq!(environment.remote_file_request_count(CONFIG_URL), 0);
    environment.clear_logs();

    // the npm one is fine
    environment.write_file("/dprint.json", r#"{ "plugins": ["npm:test-plugin@1.0.0"] }"#).unwrap();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

    // and it's used once it's cached even when its host isn't allowed
    environment.set_env_var(ENV_VAR, Some("example.com"));
    run_test_cli(vec!["check"], &environment).unwrap();
    environment.clear_logs();
  }

  #[test]
  fn should_check_redirects() {
    let environment = TestEnvironment::new();
    environment.set_env_var(ENV_VAR, Some("example.com"));
    environment.add_remote_file_redirect("https://example.com/a", "https://other.com/a");
    environment.add_remote_file_bytes("https://other.com/a", Vec::new());
    environment.clone().run_in_runtime(async move {
      let url = parse("https://example.com/a");
      let err = environment.download_file(&url, DownloadOptions::default()).await.err().unwrap();
      assert!(HostNotAllowedError::is_in(&err));
      assert_eq!(environment.remote_file_request_count("https://other.com/a"), 0);
    });
  }

  #[test]
  fn should_check_proxy_of_npmrc() {
    let environment = with_npm_plugin_environment(r#""npm:test-plugin@1.0.0""#);
    environment.write_file("/.npmrc", "https-proxy=http://user:pass@proxy.example:8080").unwrap();
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    err.assert_exit_code(12);
    let message = "is not allowed because the host of its proxy (proxy.example) is not in DPRINT_ALLOWED_HOSTS.";
    assert!(err.to_string().contains(message), "{}", err.to_string());
    assert!(!err.to_string().contains("pass"), "{}", err.to_string());
    assert_eq!(environment.remote_file_request_count(NPM_PACKUMENT_URL), 0);

    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org,proxy.example"));
    run_test_cli(vec!["fmt"], &environment).unwrap();
    environment.clear_logs();
  }

  #[test]
  fn should_not_allow_more_in_editors() {
    let environment = TestEnvironment::new();
    environment.set_download_policy(DownloadPolicy::for_editor(&environment));
    let npm_url = "https://registry.npmjs.org/package";
    let other_url = "https://example.com/plugin.wasm";
    environment.add_remote_file_bytes(npm_url, Vec::new());
    environment.add_remote_file_bytes(other_url, Vec::new());
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org,example.com"));
    environment.clone().run_in_runtime(async move {
      let download = async |url: &str| environment.download_file(&parse(url), DownloadOptions::default()).await.map(|_| ());
      assert!(download(npm_url).await.is_ok());
      // it's allowed, but isn't trusted
      assert!(UntrustedDownloadError::find(&download(other_url).await.err().unwrap()).is_some());
      // it's trusted, but isn't allowed
      environment.set_env_var(ENV_VAR, Some("example.com"));
      assert!(HostNotAllowedError::is_in(&download(npm_url).await.err().unwrap()));
      // what's neither isn't something to ask about
      environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
      let err = download(other_url).await.err().unwrap();
      assert!(HostNotAllowedError::is_in(&err));
      assert!(UntrustedDownloadError::find(&err).is_none());
    });
  }

  #[test]
  fn should_not_ask_in_editors_about_what_is_not_allowed() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo").unwrap();
    environment
      .write_file("/repo/.npmrc", "@acme:registry=https://npm.example.com/\nhttps-proxy=http://proxy.example")
      .unwrap();
    environment.set_download_policy(DownloadPolicy::for_editor(&environment));
    let base = crate::utils::PathSource::new_local(environment.canonicalize("/repo").unwrap());
    let url_plugin = PluginSourceReference::new_remote_from_str("https://example.com/plugin.wasm");
    let npm_plugin = crate::plugins::parse_plugin_source_reference("npm:@acme/plugin@1.0.0", &base, &environment).unwrap();
    let proxy = NpmrcProxy {
      npmrc_path: environment.canonicalize("/repo").unwrap().join(".npmrc").to_string_lossy().into_owned(),
      setting: "http://proxy.example".to_string(),
    };
    let get_downloads = |plugin: &PluginSourceReference| {
      let resolver = PluginResolver::new(environment.clone(), PluginCache::new(environment.clone()), PluginResolverOptions::default());
      resolver.get_disallowed_downloads(plugin)
    };
    assert_eq!(get_downloads(&url_plugin), vec!["https://example.com/plugin.wasm"]);
    assert_eq!(get_downloads(&npm_plugin).len(), 2);
    for (value, url_plugin_count, npm_plugin_count) in [
      ("example.com", 1, 0),
      ("*.example.com", 0, 1), // the registry, but not its proxy
      ("npm.example.com", 0, 1),
      ("proxy.example", 0, 0), // there's nothing to download through it
      ("registry.npmjs.org", 0, 0),
      ("npm.example.com,proxy.example", 0, 2),
      ("*", 1, 2),
    ] {
      environment.set_env_var(ENV_VAR, Some(value));
      assert_eq!(get_downloads(&url_plugin).len(), url_plugin_count, "{}", value);
      let downloads = get_downloads(&npm_plugin);
      assert_eq!(downloads.len(), npm_plugin_count, "{}: {:?}", value, downloads);
      assert_eq!(downloads.contains(&proxy.to_download()), npm_plugin_count == 2, "{}", value);
    }
  }

  #[test]
  fn should_use_cached_config_file() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file("/dprint.json", format!(r#"{{ "extends": "{}", "plugins": ["{}"] }}"#, CONFIG_URL, WASM_URL))
      .write_file("/file.txt", "text")
      .build();
    environment.add_remote_file_with_headers(CONFIG_URL, b"{}", &[("cache-control", "no-cache")]);
    run_test_cli(vec!["fmt"], &environment).unwrap();
    environment.clear_logs();
    assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1);

    // without warning each time even though it's stale
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
    run_test_cli(vec!["check"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    // unless it was asked for
    run_test_cli(vec!["check", "--reload=config"], &environment).unwrap();
    let messages = environment.take_stderr_messages();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("example.com is not in DPRINT_ALLOWED_HOSTS."), "{}", messages[0]);
    assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1);

    // and the cached plugin isn't forgotten when it can't be reloaded
    let err = run_test_cli(vec!["check", "--reload=plugins"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(
      err.to_string().contains("plugins.dprint.dev is not in DPRINT_ALLOWED_HOSTS."),
      "{}",
      err.to_string()
    );
    run_test_cli(vec!["check"], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(WASM_URL), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_skip_optional_requests_quietly() {
    let cli_url = "https://plugins.dprint.dev/cli.json";
    let environment = TestEnvironmentBuilder::new().add_remote_file(cli_url, r#"{ "version": "9.9.9" }"#).build();
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
    run_test_cli(vec!["--help"], &environment).unwrap();
    let text = environment.take_stdout_messages().join("\n");
    assert!(text.contains(ENV_VAR));
    assert!(!text.contains("Latest version"));
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    assert_eq!(environment.remote_file_request_count(cli_url), 0);
  }

  #[test]
  fn should_allow_any_https_host_for_upgrade_options() {
    let environment = TestEnvironment::new();
    let options = DownloadOptions {
      host_restriction: HostRestriction::AnyHttps,
      ..Default::default()
    };
    for value in [None, Some("registry.npmjs.org"), Some(",")] {
      environment.set_env_var(ENV_VAR, value);
      let hosts = AllowedHosts::for_download(&environment, &options);
      let url = parse("https://github.com/file");
      assert!(hosts.ensure_allows_url(&url).is_ok());
      assert!(hosts.ensure_allows_proxy(&url, "http://proxy.example:8080").is_ok());
      assert!(hosts.ensure_allows_url(&parse("http://github.com/file")).is_err());
      // only when the request asks for it
      let hosts = AllowedHosts::for_download(&environment, &DownloadOptions::default());
      assert_eq!(hosts.ensure_allows_url(&url).is_ok(), value.is_none());
    }
  }

  #[test]
  fn should_not_restrict_upgrade() {
    let cli_url = "https://plugins.dprint.dev/cli.json";
    let redirected_url = "https://other.example/cli.json";
    let bundle_url = "https://github.com/dprint/dprint/releases/download/9.9.9/packslip.sigstore.json";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file(redirected_url, r#"{ "version": "9.9.9" }"#)
      .build();
    environment.add_remote_file_redirect(cli_url, redirected_url);
    let exe_path = environment.current_exe().unwrap();
    environment.mk_dir_all(exe_path.parent().unwrap()).unwrap();
    environment.write_file(&exe_path, "").unwrap();
    environment
      .set_file_permissions(&exe_path, crate::environment::FilePermissions::Test(Default::default()))
      .unwrap();
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    // the release was requested
    assert!(!err.to_string().contains(ENV_VAR), "{}", err.to_string());
    assert_eq!(environment.remote_file_request_count(redirected_url), 1);
    assert_eq!(environment.remote_file_request_count(bundle_url), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_suggest_npm_specifier_when_adding_by_name() {
    let environment = with_npm_plugin_environment("");
    environment.set_env_var(ENV_VAR, Some("registry.npmjs.org"));
    for (name, specifier) in [("typescript", "npm:@dprint/typescript"), ("scope/name", "npm:<package>")] {
      let err = run_test_cli(vec!["add", name], &environment).err().unwrap();
      assert!(
        err.to_string().starts_with(&format!(
          "Failed finding the plugin by name. Maybe specify an npm package instead (ex. `dprint add {}`): Downloading",
          specifier
        )),
        "{}",
        err.to_string()
      );
    }
    run_test_cli(vec!["add", "npm:test-plugin@1.0.0"], &environment).unwrap();
    environment.clear_logs();
  }

  #[test]
  fn should_warn_once_about_invalid_values() {
    let environment = with_npm_plugin_environment(r#""npm:test-plugin@1.0.0""#);
    environment.set_env_var(ENV_VAR, Some("a.*.com,registry.npmjs.org"));
    for args in [vec!["--version"], vec!["completions", "bash"], vec!["clear-cache"]] {
      run_test_cli(args, &environment).unwrap();
      assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
      environment.clear_logs();
    }
    for args in [vec!["install"], vec!["fmt"], vec!["check"], vec!["--help"]] {
      run_test_cli(args, &environment).unwrap();
      let messages = environment.take_stderr_messages();
      let count = messages.iter().filter(|message| **message == invalid_value_message("a.*.com")).count();
      assert_eq!(count, 1, "{:?}", messages);
      environment.clear_logs();
    }
  }

  fn with_npm_plugin_environment(plugins: &str) -> TestEnvironment {
    let tarball_url = "https://registry.npmjs.org/test-plugin/-/test-plugin-1.0.0.tgz";
    let packument = serde_json::json!({ "versions": { "1.0.0": { "dist": { "tarball": tarball_url } } } });
    TestEnvironmentBuilder::with_remote_wasm_plugin()
      .add_remote_file(NPM_PACKUMENT_URL, &packument.to_string())
      .add_remote_file_bytes(
        tarball_url,
        create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]),
      )
      .add_remote_file(CONFIG_URL, "{}")
      .write_file("/dprint.json", format!(r#"{{ "plugins": [{}] }}"#, plugins))
      .write_file("/file.txt", "text")
      .build()
  }

  fn get_allowed_hosts(value: &str) -> AllowedHosts {
    let environment = TestEnvironment::new();
    environment.set_env_var(ENV_VAR, Some(value));
    AllowedHosts::from_env(&environment)
  }

  fn parse(url: &str) -> Url {
    Url::parse(url).unwrap()
  }

  fn invalid_value_message(value: &str) -> String {
    format!(
      "Ignoring invalid value \"{value}\" in DPRINT_ALLOWED_HOSTS. Expected a comma-separated list of hosts (ex. \"registry.npmjs.org\" or \"*.npmjs.org\" for its subdomains)."
    )
  }
}
