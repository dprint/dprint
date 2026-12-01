use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;
use deno_terminal::colors;
use parking_lot::Mutex;
use url::Url;

use self::unsafe_certs::NoCertificateVerification;

use super::AllowedHosts;
use super::Logger;
use super::certs::get_root_cert_store;
use super::logging::ProgressBarStyle;
use super::logging::ProgressBarsCell;
use super::no_proxy::NoProxy;
use crate::environment::DownloadOptions;
use crate::environment::DownloadProxy;
use crate::environment::DownloadedFile;

const MAX_RETRIES: u8 = 2;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a whole request may take when failing fast.
const FAIL_FAST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait on a server that was connected to for each part of its response.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How many times larger than the gzip content to reserve at most for decompressing it.
const MAX_GZIP_RESERVE_RATIO: usize = 20;

pub struct RealUrlDownloader {
  progress_bars: ProgressBarsCell,
  client_store: Arc<ClientStore<RealProxyUrlProvider>>,
  logger: Arc<Logger>,
}

impl RealUrlDownloader {
  pub fn new(
    progress_bars: ProgressBarsCell,
    logger: Arc<Logger>,
    no_proxy: NoProxy,
    unsafely_ignore_certificates: Option<UnsafelyIgnoreCertificates>,
  ) -> Result<Self> {
    Ok(Self {
      progress_bars,
      client_store: Arc::new(ClientStore {
        clients: Default::default(),
        logger: logger.clone(),
        no_proxy,
        proxy_url_provider: RealProxyUrlProvider,
        unsafely_ignore_certificates,
      }),
      logger,
    })
  }

  pub async fn download(&self, url: &Url, options: DownloadOptions<'_>, allowed_hosts: &AllowedHosts) -> Result<Option<DownloadedFile>> {
    let client = self.get_client(url, options.proxy, allowed_hosts).await?;
    let max_retries = if options.fail_fast { 0 } else { MAX_RETRIES };
    let mut last_error = None;
    for retry_count in 0..=max_retries {
      match self.inner_download(url, options, retry_count, &client).await {
        Ok(result) => return Ok(result),
        // it would be too large again
        Err(err) if err.is::<DownloadTooLargeError>() => return Err(err),
        Err(err) => {
          if retry_count < max_retries {
            log_debug!(self.logger, "Error downloading {} ({}/{}): {:#}", url, retry_count, max_retries, err);
          }
          last_error = Some(err);
        }
      }
    }
    Err(last_error.unwrap())
  }

  #[cfg(test)]
  pub fn download_no_retries_for_testing(&self, url: &str) -> Result<Option<Vec<u8>>> {
    let url = Url::parse(url)?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
      let client = self.get_client(&url, DownloadProxy::Environment, &AllowedHosts::any()).await?;
      Ok(self.inner_download(&url, DownloadOptions::default(), 0, &client).await?.map(|r| r.content))
    })
  }

  async fn get_client(&self, url: &Url, proxy: DownloadProxy<'_>, allowed_hosts: &AllowedHosts) -> Result<ClientWithProxy> {
    let kind = match url.scheme() {
      "https" => UrlKind::Https,
      "http" => UrlKind::Http,
      _ => bail!("Not implemented url scheme: {}", url),
    };
    allowed_hosts.ensure_allows_url(url)?;
    let proxy = self.client_store.resolve_proxy(kind, url, proxy);
    // IMPORTANT: Check what the request is really sent through, whichever setting
    // it's from, because that's what's connected to.
    if let Some(proxy) = &proxy {
      allowed_hosts.ensure_allows_proxy(url, proxy)?;
    }
    // creating a client is expensive because it loads the certificates
    let client_store = self.client_store.clone();
    dprint_core::async_runtime::spawn_blocking(move || client_store.get(proxy)).await?
  }

  async fn inner_download(&self, url: &Url, options: DownloadOptions<'_>, retry_count: u8, client: &ClientWithProxy) -> Result<Option<DownloadedFile>> {
    let mut request = client.client.get(url.clone()).build()?;
    if options.fail_fast {
      *request.timeout_mut() = Some(FAIL_FAST_TIMEOUT);
    }
    // ask for gzip and decompress it below rather than with reqwest's gzip
    // feature, which removes the content-length the progress bar uses as its total
    request
      .headers_mut()
      .insert(reqwest::header::ACCEPT_ENCODING, reqwest::header::HeaderValue::from_static("gzip"));
    if let Some(auth) = options.auth {
      // replaces the header reqwest creates for credentials in the url
      request.headers_mut().insert(reqwest::header::AUTHORIZATION, auth.parse()?);
    }
    // an invalid cached validator just means asking for the content
    if let Some(etag) = options.cache_validators.etag.and_then(|v| v.parse().ok()) {
      request.headers_mut().insert(reqwest::header::IF_NONE_MATCH, etag);
    }
    if let Some(last_modified) = options.cache_validators.last_modified.and_then(|v| v.parse().ok()) {
      request.headers_mut().insert(reqwest::header::IF_MODIFIED_SINCE, last_modified);
    }
    let mut resp = match client.client.execute(request).await {
      Ok(resp) => resp,
      Err(err) => {
        bail!("Error downloading {} - {}", url, get_request_error_message(url, &err, client.proxy.as_deref()))
      }
    };

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
      return Ok(None);
    }
    let mut headers: HashMap<String, String> = HashMap::with_capacity(resp.headers().len());
    for (name, value) in resp.headers() {
      let Ok(value) = std::str::from_utf8(value.as_bytes()) else {
        continue;
      };
      // a header sent on multiple lines is the same as a comma separated one
      match headers.entry(name.as_str().to_string()) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
          let existing = entry.get_mut();
          existing.push_str(", ");
          existing.push_str(value);
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
          entry.insert(value.to_string());
        }
      }
    }

    if status == reqwest::StatusCode::NOT_MODIFIED && !options.cache_validators.is_empty() {
      return Ok(Some(DownloadedFile {
        headers,
        content: vec![],
        not_modified: true,
      }));
    }
    if status.is_redirection() {
      if !headers.contains_key("location") {
        bail!("Error downloading {} - {} without a location to redirect to", url, status.as_u16());
      }
      return Ok(Some(DownloadedFile {
        headers,
        content: vec![],
        not_modified: false,
      }));
    }
    if !status.is_success() {
      match status.canonical_reason() {
        Some(reason) => bail!("Error downloading {} - {} {}", url, status.as_u16(), reason),
        None => bail!("Error downloading {} - {}", url, status.as_u16()),
      }
    }

    let total_size = headers.get("content-length").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let max_size = options.max_size.unwrap_or(usize::MAX);
    let too_large_error = || DownloadTooLargeError { url: url.clone(), max_size };
    // check this before reserving what the server says
    if total_size > max_size {
      return Err(too_large_error().into());
    }
    let mut content = Vec::new();
    content.try_reserve_exact(total_size)?;
    let progress = self.progress_bars.get().map(|progress_bars| {
      let mut message = format!("Downloading {}", url);
      if retry_count > 0 {
        message.push_str(&format!(" (Retry {}/{})", retry_count, MAX_RETRIES))
      }
      progress_bars.add_progress(message, ProgressBarStyle::Download, total_size)
    });
    loop {
      match resp.chunk().await {
        Ok(Some(chunk)) => {
          // the content-length isn't always provided
          if chunk.len() > max_size - content.len() {
            return Err(too_large_error().into());
          }
          content.extend_from_slice(&chunk);
          if let Some(progress) = &progress {
            progress.set_position(content.len());
          }
        }
        Ok(None) => break,
        Err(err) => {
          bail!("Error downloading {} - {}", url, get_request_error_message(url, &err, client.proxy.as_deref()))
        }
      }
    }
    if let Some(progress) = progress {
      progress.finish();
    }
    // an empty body has nothing to decompress
    if !content.is_empty()
      && headers
        .get("content-encoding")
        .is_some_and(|encoding| encoding.trim().eq_ignore_ascii_case("gzip"))
    {
      content = match decompress_gzip(&content, max_size) {
        Ok(Some(content)) => content,
        Ok(None) => return Err(too_large_error().into()),
        Err(err) => bail!("Error downloading {} - Could not decompress the gzip content: {}", url, err),
      };
      // these described the compressed content
      headers.remove("content-encoding");
      headers.remove("content-length");
    }
    Ok(Some(DownloadedFile {
      headers,
      content,
      not_modified: false,
    }))
  }
}

#[derive(Debug, thiserror::Error)]
#[error("Error downloading {url} - It is larger than the maximum of {max_size} bytes.")]
pub struct DownloadTooLargeError {
  pub url: Url,
  pub max_size: usize,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
enum UrlKind {
  Http,
  Https,
}

trait ProxyProvider {
  fn get_proxy(&self, kind: UrlKind) -> Option<&'static str>;
}

struct RealProxyUrlProvider;

impl ProxyProvider for RealProxyUrlProvider {
  fn get_proxy(&self, kind: UrlKind) -> Option<&'static str> {
    fn read_proxy_env_var(env_var_name: &str) -> Option<String> {
      // too much of a hassle to create a seam for the env var reading
      // and this struct is created before an env is created anyway
      #[allow(clippy::disallowed_methods)]
      std::env::var(env_var_name.to_uppercase())
        .ok()
        .or_else(|| std::env::var(env_var_name.to_lowercase()).ok())
        .filter(|v| !v.is_empty())
    }

    static HTTP_PROXY: OnceLock<Option<String>> = OnceLock::new();
    static HTTPS_PROXY: OnceLock<Option<String>> = OnceLock::new();

    match kind {
      UrlKind::Http => HTTP_PROXY.get_or_init(|| read_proxy_env_var("HTTP_PROXY")).as_deref(),
      UrlKind::Https => HTTPS_PROXY.get_or_init(|| read_proxy_env_var("HTTPS_PROXY")).as_deref(),
    }
  }
}

#[derive(Clone)]
struct ClientWithProxy {
  client: reqwest::Client,
  /// The proxy the client sends its requests through.
  proxy: Option<String>,
}

struct ClientStore<TProxyUrlProvider: ProxyProvider> {
  clients: Mutex<HashMap<Option<String>, reqwest::Client>>,
  logger: Arc<Logger>,
  no_proxy: NoProxy,
  proxy_url_provider: TProxyUrlProvider,
  unsafely_ignore_certificates: Option<UnsafelyIgnoreCertificates>,
}

impl<TProxyUrlProvider: ProxyProvider> ClientStore<TProxyUrlProvider> {
  /// Gets the proxy to request the url through, if any.
  pub fn resolve_proxy(&self, kind: UrlKind, url: &Url, proxy: DownloadProxy<'_>) -> Option<String> {
    let proxy = match proxy {
      DownloadProxy::Environment => self.proxy_url_provider.get_proxy(kind),
      DownloadProxy::Url(proxy) | DownloadProxy::Npmrc { url: proxy, .. } => Some(proxy),
      DownloadProxy::Direct => None,
    };
    let proxy = proxy.filter(|_| match url.host_str() {
      Some(host) => !self.no_proxy.contains(host),
      None => true,
    });
    proxy.map(|proxy| proxy.to_string())
  }

  /// Gets the client that sends its requests through the proxy.
  pub fn get(&self, proxy: Option<String>) -> Result<ClientWithProxy> {
    let mut clients = self.clients.lock();
    let client = match clients.get(&proxy) {
      Some(client) => client.clone(),
      None => {
        // blocking the lock isn't too bad here because generally
        // there will only ever be one of these created ever
        let client = self.build_client(proxy.as_deref())?;
        clients.insert(proxy.clone(), client.clone());
        client
      }
    };
    Ok(ClientWithProxy { client, proxy })
  }

  fn build_client(&self, proxy: Option<&str>) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
      .user_agent(concat!("dprint/", env!("CARGO_PKG_VERSION")))
      // redirects are handled by the downloader
      .redirect(reqwest::redirect::Policy::none())
      .connect_timeout(CONNECT_TIMEOUT)
      .read_timeout(READ_TIMEOUT)
      // the certificates are needed even for an http url because the
      // connection to an https proxy is made over TLS as well
      .tls_backend_preconfigured(self.build_tls_config()?);
    let builder = match proxy {
      Some(proxy) => builder.proxy(parse_proxy(proxy)?),
      // reqwest otherwise reads the proxy from the environment itself
      None => builder.no_proxy(),
    };
    Ok(builder.build()?)
  }

  fn build_tls_config(&self) -> Result<rustls::ClientConfig> {
    static INSTALLED_PROVIDER: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INSTALLED_PROVIDER.get_or_init(|| {
      if let Some(ignored) = &self.unsafely_ignore_certificates {
        log_warn!(
          self.logger,
          "{} Unsafely ignoring {} TLS certificates!",
          colors::yellow("Warning"),
          if ignored.0.is_empty() { "all" } else { "some" }
        );
      }
      let previous_provider = rustls::crypto::ring::default_provider().install_default();
      debug_assert!(previous_provider.is_ok());
    });

    #[allow(clippy::disallowed_methods)]
    let root_store = Arc::new(get_root_cert_store(&self.logger, &|env_var| std::env::var(env_var).ok(), &|file_path| {
      std::fs::read(file_path)
    })?);
    let mut config = rustls::ClientConfig::builder().with_root_certificates(root_store.clone()).with_no_client_auth();
    if let Some(unsafe_certificates) = &self.unsafely_ignore_certificates {
      config
        .dangerous()
        .set_certificate_verifier(Arc::new(NoCertificateVerification::new(unsafe_certificates.0.clone(), root_store)?));
    }
    Ok(config)
  }
}

/// Gets the url of the proxy that's connected to without its credentials from
/// the text of a proxy setting (see `parse_proxy`).
pub fn get_proxy_url(text: &str) -> Result<Url> {
  let (url, _) = split_proxy_credentials(text)?;
  Url::parse(&url).map_err(|_| anyhow::anyhow!("Invalid proxy {}.", display_proxy(text)))
}

/// Creates a proxy from the text of a proxy setting, which has the
/// form `<protocol>://<user>:<password>@<host>:<port>` where everything
/// but the host is optional.
fn parse_proxy(text: &str) -> Result<reqwest::Proxy> {
  let (_, credentials) = split_proxy_credentials(text)?;
  // IMPORTANT: Use the parsed url so that what's connected to is what's checked
  // by `AllowedHosts`.
  let Ok(proxy) = reqwest::Proxy::all(get_proxy_url(text)?) else {
    bail!("Invalid proxy {}.", display_proxy(text));
  };
  Ok(match credentials {
    Some(credentials) => {
      let (username, password) = credentials.split_once(':').unwrap_or((credentials, ""));
      // these get percent decoded before they're sent, so
      // escape the percent signs to have them sent as written
      proxy.basic_auth(&username.replace('%', "%25"), &password.replace('%', "%25"))
    }
    None => proxy,
  })
}

/// Splits the text of a proxy setting into the text of its url and its credentials.
fn split_proxy_credentials(text: &str) -> Result<(String, Option<&str>)> {
  let (scheme, rest) = match split_proxy_scheme(text) {
    (Some(scheme), rest) => (scheme.to_ascii_lowercase(), rest),
    (None, rest) => ("http".to_string(), rest),
  };
  let scheme = match scheme.as_str() {
    // have the proxy resolve the host instead of resolving it locally, which
    // is what a socks5 proxy has always been used for here
    "socks" | "socks5" => "socks5h",
    "http" | "https" | "socks4" | "socks4a" | "socks5h" => scheme.as_str(),
    _ => bail!("Invalid proxy {}. Its scheme is not supported.", display_proxy(text)),
  };
  // the credentials are provided separately from the url so that
  // they may contain characters that aren't allowed in one
  let (credentials, address) = match rest.rsplit_once('@') {
    Some((credentials, address)) => (Some(credentials), address),
    None => (None, rest),
  };
  if address.is_empty() {
    bail!("Invalid proxy {}.", display_proxy(text));
  }
  Ok((format!("{}://{}", scheme, address), credentials))
}

/// Describes why a request failed without repeating the url, which reqwest's
/// own message does.
fn get_request_error_message(url: &Url, err: &reqwest::Error, proxy: Option<&str>) -> String {
  let host = url.host_str().unwrap_or(url.as_str());
  let is_proxy_unreachable = proxy.is_some_and(|proxy| is_proxy_unreachable_error(err, proxy));
  let proxy = proxy.map(display_proxy);
  let target = match &proxy {
    Some(proxy) => format!("{} through the proxy {}", host, proxy),
    None => host.to_string(),
  };
  if err.is_timeout() {
    if err.is_connect() {
      format!("Timed out connecting to {}.", target)
    } else {
      format!("Timed out waiting for a response from {}.", target)
    }
  } else if let Some(proxy) = proxy.as_ref().filter(|_| is_proxy_unreachable) {
    format!("Could not connect to the proxy {}: {}.", proxy, get_root_cause_text(err))
  } else if err.is_connect() {
    format!("Could not connect to {}: {}.", target, get_root_cause_text(err))
  } else {
    match &proxy {
      Some(proxy) => format!("{} (using the proxy {})", get_root_cause_text(err), proxy),
      None => get_root_cause_text(err),
    }
  }
}

/// Whether the request failed because the proxy couldn't be connected to,
/// as opposed to the proxy not being able to connect to the host.
///
/// The errors that say this aren't exposed, so this goes by their text. When
/// that doesn't match, the message falls back to not saying which it was.
fn is_proxy_unreachable_error(err: &reqwest::Error, proxy: &str) -> bool {
  // a host is only resolved and connected to by the proxy, so failing to do
  // either here is about the proxy. The exception is a socks4 proxy, where
  // the host is resolved before asking the proxy to connect to it
  let resolves_host_locally = split_proxy_scheme(proxy).0.is_some_and(|scheme| scheme.eq_ignore_ascii_case("socks4"));
  let mut cause: Option<&dyn std::error::Error> = Some(err);
  while let Some(current) = cause {
    let text = current.to_string();
    if text == "tcp connect error" || text == "dns error" && !resolves_host_locally {
      return true;
    }
    // what's said when the connection a tunnel or socks proxy needs fails
    if text.ends_with("failed to create underlying connection") {
      return true;
    }
    cause = current.source();
  }
  false
}

/// reqwest's errors wrap the one that says what went wrong.
fn get_root_cause_text(err: &reqwest::Error) -> String {
  let mut cause: &dyn std::error::Error = err;
  while let Some(source) = cause.source() {
    cause = source;
  }
  cause.to_string().trim_end_matches('.').to_string()
}

/// The proxy without its credentials, for showing in messages.
fn display_proxy(proxy: &str) -> String {
  let (scheme, rest) = split_proxy_scheme(proxy);
  let address = rest.rsplit_once('@').map(|(_, address)| address).unwrap_or(rest);
  match scheme {
    Some(scheme) => format!("{}://{}", scheme, address),
    None => address.to_string(),
  }
}

/// Splits the text of a proxy setting into its scheme, when it
/// has one, and what follows it without any trailing slashes.
fn split_proxy_scheme(proxy: &str) -> (Option<&str>, &str) {
  match proxy.split_once("://") {
    // otherwise the `://` is in the credentials of a proxy without a scheme
    Some((scheme, rest)) if scheme.chars().all(|c| c.is_ascii_alphanumeric()) => (Some(scheme), rest.trim_end_matches('/')),
    _ => (None, proxy.trim_end_matches('/')),
  }
}

/// Decompresses the content, which is `None` when that's larger than the maximum size.
fn decompress_gzip(content: &[u8], max_size: usize) -> std::io::Result<Option<Vec<u8>>> {
  let mut decompressed = Vec::new();
  // the last four bytes are the decompressed size of the last member, which
  // comes from the server, so cap how much of it is reserved
  if let Some(size) = content.last_chunk::<4>().map(|bytes| u32::from_le_bytes(*bytes) as usize) {
    _ = decompressed.try_reserve_exact(size.min(content.len().saturating_mul(MAX_GZIP_RESERVE_RATIO)).min(max_size));
  }
  // a gzip body may be made of several members one after another
  flate2::read::MultiGzDecoder::new(content)
    .take((max_size as u64).saturating_add(1))
    .read_to_end(&mut decompressed)?;
  Ok((decompressed.len() <= max_size).then_some(decompressed))
}

#[derive(Debug, Clone)]
pub struct UnsafelyIgnoreCertificates(Arc<Vec<String>>);

impl UnsafelyIgnoreCertificates {
  pub fn new(ic_allowlist: Vec<String>) -> Self {
    Self(Arc::new(ic_allowlist))
  }

  pub fn from_env() -> Option<Self> {
    let var = std::env::var_os("DPRINT_IGNORE_CERTS")?;
    if var == "1" {
      Some(Self::new(Vec::new()))
    } else {
      let var = var.to_str()?;
      Some(Self::new(var.split(",").map(|v| v.to_string()).collect()))
    }
  }
}

mod unsafe_certs {
  use std::net::IpAddr;
  use std::sync::Arc;

  use rustls::DigitallySignedStruct;
  use rustls::RootCertStore;
  use rustls::client::WebPkiServerVerifier;
  use rustls::client::danger::HandshakeSignatureValid;
  use rustls::client::danger::ServerCertVerified;
  use rustls::client::danger::ServerCertVerifier;
  use rustls::pki_types::ServerName;
  use rustls::server::VerifierBuilderError;

  // Below code copied and adapted from https://github.com/denoland/deno/blob/540fe7d9e46d6e734af1ce737adf90e8fc00dff8/ext/tls/lib.rs#L68
  // Copyright 2018-2025 the Deno authors. MIT license.

  #[derive(Debug)]
  pub struct NoCertificateVerification {
    ic_allowlist: Arc<Vec<String>>,
    default_verifier: Arc<WebPkiServerVerifier>,
  }

  impl NoCertificateVerification {
    pub fn new(ic_allowlist: Arc<Vec<String>>, root_cert_store: Arc<RootCertStore>) -> Result<Self, VerifierBuilderError> {
      Ok(Self {
        ic_allowlist,
        default_verifier: WebPkiServerVerifier::builder(root_cert_store).build()?,
      })
    }
  }

  impl ServerCertVerifier for NoCertificateVerification {
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
      self.default_verifier.supported_verify_schemes()
    }

    fn verify_server_cert(
      &self,
      end_entity: &rustls::pki_types::CertificateDer<'_>,
      intermediates: &[rustls::pki_types::CertificateDer<'_>],
      server_name: &rustls::pki_types::ServerName<'_>,
      ocsp_response: &[u8],
      now: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
      if self.ic_allowlist.is_empty() {
        return Ok(ServerCertVerified::assertion());
      }
      let dns_name_or_ip_address = match server_name {
        ServerName::DnsName(dns_name) => dns_name.as_ref().to_owned(),
        ServerName::IpAddress(ip_address) => Into::<IpAddr>::into(*ip_address).to_string(),
        _ => {
          // NOTE(bartlomieju): `ServerName` is a non-exhaustive enum
          // so we have this catch all errors here.
          return Err(rustls::Error::General("Unknown `ServerName` variant".to_string()));
        }
      };
      if self.ic_allowlist.contains(&dns_name_or_ip_address) {
        Ok(ServerCertVerified::assertion())
      } else {
        self
          .default_verifier
          .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
      }
    }

    fn verify_tls12_signature(
      &self,
      message: &[u8],
      cert: &rustls::pki_types::CertificateDer,
      dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
      if self.ic_allowlist.is_empty() {
        return Ok(HandshakeSignatureValid::assertion());
      }
      filter_invalid_encoding_err(self.default_verifier.verify_tls12_signature(message, cert, dss))
    }

    fn verify_tls13_signature(
      &self,
      message: &[u8],
      cert: &rustls::pki_types::CertificateDer,
      dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
      if self.ic_allowlist.is_empty() {
        return Ok(HandshakeSignatureValid::assertion());
      }
      filter_invalid_encoding_err(self.default_verifier.verify_tls13_signature(message, cert, dss))
    }
  }

  fn filter_invalid_encoding_err(to_be_filtered: Result<HandshakeSignatureValid, rustls::Error>) -> Result<HandshakeSignatureValid, rustls::Error> {
    match to_be_filtered {
      Err(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)) => Ok(HandshakeSignatureValid::assertion()),
      res => res,
    }
  }
}

#[cfg(test)]
mod test {
  use std::io::ErrorKind;
  use std::process::Child;
  use std::process::Command;
  use std::process::Stdio;
  use std::sync::Arc;
  use std::time::Duration;

  use crate::environment::DownloadOptions;
  use crate::environment::DownloadProxy;
  use crate::utils::LogLevel;
  use crate::utils::Logger;
  use crate::utils::LoggerOptions;
  use crate::utils::NoProxy;
  use crate::utils::url::ProxyProvider;

  use super::ClientStore;
  use super::RealUrlDownloader;
  use super::UrlKind;
  use crate::environment::Environment;
  use crate::utils::AllowedHosts;

  #[test]
  fn client_store_resolves_proxy() {
    struct TestProxyProvider;
    impl ProxyProvider for TestProxyProvider {
      fn get_proxy(&self, _kind: UrlKind) -> Option<&'static str> {
        Some("user:p@ssw0rd@localhost:9999")
      }
    }

    let client_store = ClientStore {
      clients: Default::default(),
      logger: Arc::new(Logger::new(&LoggerOptions {
        initial_context_name: "test".to_string(),
        is_stdout_machine_readable: false,
        closed_stdout_exit_code: None,
        log_level: LogLevel::Debug,
      })),
      no_proxy: NoProxy::from_string("dprint.dev"),
      proxy_url_provider: TestProxyProvider,
      unsafely_ignore_certificates: None,
    };
    let resolve = |url: &str, proxy: DownloadProxy<'_>| client_store.resolve_proxy(UrlKind::Http, &url.parse().unwrap(), proxy);
    let env_proxy = Some("user:p@ssw0rd@localhost:9999".to_string());

    assert_eq!(resolve("http://example.com", DownloadProxy::Environment), env_proxy);
    assert_eq!(resolve("http://other.com", DownloadProxy::Environment), env_proxy);
    assert_eq!(resolve("http://dprint.dev", DownloadProxy::Environment), None);

    // a proxy for the request takes the place of the environment's, but
    // not for a host that's excluded from being proxied
    let other_proxy = DownloadProxy::Url("https://other-proxy:8080");
    assert_eq!(resolve("http://example.com", other_proxy), Some("https://other-proxy:8080".to_string()));
    assert_eq!(resolve("http://dprint.dev", other_proxy), None);

    // a direct request doesn't go through the environment's proxy
    assert_eq!(resolve("http://example.com", DownloadProxy::Direct), None);

    // one client is created per proxy
    client_store.get(env_proxy.clone()).unwrap();
    client_store.get(env_proxy.clone()).unwrap();
    assert_eq!(client_store.clients.lock().len(), 1);
    client_store.get(None).unwrap();
    assert_eq!(client_store.get(None).unwrap().proxy, None);
    assert_eq!(client_store.clients.lock().len(), 2);

    // the credentials aren't shown when the proxy can't be used
    let err = client_store.get(Some("ftp://user:p@ssw0rd@other-proxy:8080".to_string())).err().unwrap();
    assert_eq!(format!("{:#}", err), "Invalid proxy ftp://other-proxy:8080. Its scheme is not supported.");
  }

  #[test]
  fn parses_proxies() {
    use super::parse_proxy;

    for text in [
      "proxy.corp:8080",
      "proxy.corp:8080/",
      "HTTP://proxy.corp:8080/",
      "https://proxy.corp",
      "socks4://proxy.corp",
      "socks5://proxy.corp:1081",
      "socks5h://[::1]:1081",
      "http://user:p@ss@proxy.corp:8080",
      "http://DOMAIN\\user:pass@proxy.corp:8080",
      "http://user:p /?#ss@proxy.corp:8080",
      "user@proxy.corp",
    ] {
      assert!(parse_proxy(text).is_ok(), "{}", text);
    }
    assert_eq!(
      parse_proxy("ftp://user:pass@proxy.corp").err().unwrap().to_string(),
      "Invalid proxy ftp://proxy.corp. Its scheme is not supported."
    );
    assert_eq!(
      parse_proxy("http://user:pass@proxy corp").err().unwrap().to_string(),
      "Invalid proxy http://proxy corp."
    );

    assert_eq!(parse_proxy("http://").err().unwrap().to_string(), "Invalid proxy http://.");

    assert_eq!(super::display_proxy("user:p@ssw0rd@localhost:9999"), "localhost:9999");
    assert_eq!(super::display_proxy("socks5://localhost:9999/"), "socks5://localhost:9999");
    // the credentials of a proxy without a scheme may look like they have one
    assert_eq!(super::display_proxy("user:pa://ss@localhost:9999"), "localhost:9999");
  }

  #[test]
  fn request_error_message_when_cannot_connect() {
    let downloader = create_direct_downloader();
    // bind then drop a listener to get a port nothing is listening on
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{}/file", port);
    let message = downloader.download_no_retries_for_testing(&url).unwrap_err().to_string();
    let expected_start = format!("Error downloading {} - Could not connect to 127.0.0.1: ", url);
    assert!(message.starts_with(&expected_start), "{}", message);
  }

  #[tokio::test]
  async fn downloads_from_server() {
    let origin = start_test_server(|path, headers| {
      let header = |name: &str| {
        headers
          .iter()
          .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
          .map(|(_, value)| value.to_string())
      };
      match path {
        "/ok" => "200 OK\r\nContent-Length: 2\r\nX-Test: value\r\n\r\nHi".to_string(),
        "/auth" => {
          // every value when the header is sent more than once
          let authorization = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
          format!("200 OK\r\nContent-Length: {}\r\n\r\n{}", authorization.len(), authorization)
        }
        "/user-agent" => {
          let user_agent = header("user-agent").unwrap_or_default();
          format!("200 OK\r\nContent-Length: {}\r\n\r\n{}", user_agent.len(), user_agent)
        }
        "/redirect-utf8" => "302 Found\r\nLocation: /f\u{fc}\r\nContent-Length: 0\r\n\r\n".to_string(),
        "/redirect" => "302 Found\r\nLocation: /ok\r\nContent-Length: 0\r\n\r\n".to_string(),
        "/redirect-nowhere" => "302 Found\r\nContent-Length: 0\r\n\r\n".to_string(),
        "/forbidden" => "403 Forbidden\r\nContent-Length: 4\r\n\r\nNope".to_string(),
        _ => "404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
      }
    });

    let downloader = create_direct_downloader();
    let download = async |path: &str, auth: Option<&str>| {
      let url = format!("{}{}", origin, path).parse().unwrap();
      downloader
        .download(&url, DownloadOptions { auth, ..Default::default() }, &AllowedHosts::any())
        .await
    };

    let file = download("/ok", None).await.unwrap().unwrap();
    assert_eq!(file.content, b"Hi");
    assert_eq!(file.headers.get("x-test").map(|v| v.as_str()), Some("value"));
    assert_eq!(download("/auth", Some("Bearer T")).await.unwrap().unwrap().content, b"Bearer T");
    assert_eq!(download("/auth", None).await.unwrap().unwrap().content, b"");
    assert_eq!(
      String::from_utf8(download("/user-agent", None).await.unwrap().unwrap().content).unwrap(),
      format!("dprint/{}", env!("CARGO_PKG_VERSION"))
    );

    // the provided auth is used over the credentials in a url
    {
      let url = format!("{}/auth", origin.replace("http://", "http://user:pass@")).parse().unwrap();
      let options = DownloadOptions {
        auth: Some("Bearer T"),
        ..Default::default()
      };
      assert_eq!(
        downloader.download(&url, options, &AllowedHosts::any()).await.unwrap().unwrap().content,
        b"Bearer T"
      );
      // base64 of `user:pass`
      let file = downloader.download(&url, Default::default(), &AllowedHosts::any()).await.unwrap().unwrap();
      assert_eq!(file.content, b"Basic dXNlcjpwYXNz");
    }

    // redirects are left for the caller to follow
    let file = download("/redirect", None).await.unwrap().unwrap();
    assert_eq!(file.headers.get("location").map(|v| v.as_str()), Some("/ok"));
    assert_eq!(file.content, b"");
    let file = download("/redirect-utf8", None).await.unwrap().unwrap();
    assert_eq!(file.headers.get("location").map(|v| v.as_str()), Some("/f\u{fc}"));
    assert_eq!(
      download("/redirect-nowhere", None).await.err().unwrap().to_string(),
      format!("Error downloading {}/redirect-nowhere - 302 without a location to redirect to", origin)
    );

    assert!(download("/missing", None).await.unwrap().is_none());
    assert_eq!(
      download("/forbidden", None).await.err().unwrap().to_string(),
      format!("Error downloading {}/forbidden - 403 Forbidden", origin)
    );
  }

  #[tokio::test]
  async fn downloads_gzip_content() {
    use std::io::Write;

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(b"Hello there").unwrap();
    let compressed = encoder.finish().unwrap();
    // the decompressed size in the gzip trailer is reserved up front
    let decompressed = super::decompress_gzip(&compressed, usize::MAX).unwrap().unwrap();
    assert_eq!(decompressed, b"Hello there");
    assert_eq!(decompressed.capacity(), decompressed.len());
    let origin = start_test_server(move |path, headers| {
      let accept_encoding = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("accept-encoding"))
        .map(|(_, value)| value.as_str())
        .unwrap_or_default();
      let (encoding, body) = match path {
        "/accept-encoding" => ("identity", accept_encoding.as_bytes().to_vec()),
        "/gzip" => ("gzip", compressed.clone()),
        "/upper-gzip" => ("GZIP", compressed.clone()),
        "/empty" => ("gzip", Vec::new()),
        "/invalid" => ("gzip", b"Hello there".to_vec()),
        _ => return b"404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
      };
      let mut response = format!(
        "200 OK\r\nContent-Encoding: {}\r\nContent-Length: {}\r\nX-Test: value\r\n\r\n",
        encoding,
        body.len()
      )
      .into_bytes();
      response.extend(body);
      response
    });

    let downloader = create_direct_downloader();
    let download = async |path: &str| {
      let url = format!("{}{}", origin, path).parse().unwrap();
      downloader.download(&url, Default::default(), &AllowedHosts::any()).await
    };

    let file = download("/accept-encoding").await.unwrap().unwrap();
    assert_eq!(file.content, b"gzip");
    // other encodings are left as is
    assert_eq!(file.headers.get("content-encoding").map(|v| v.as_str()), Some("identity"));
    assert_eq!(download("/empty").await.unwrap().unwrap().content, b"");
    for path in ["/gzip", "/upper-gzip"] {
      let file = download(path).await.unwrap().unwrap();
      assert_eq!(file.content, b"Hello there");
      // the headers that described the compressed content are removed
      assert_eq!(file.headers.get("content-encoding"), None);
      assert_eq!(file.headers.get("content-length"), None);
      assert_eq!(file.headers.get("x-test").map(|v| v.as_str()), Some("value"));
    }
    let message = download("/invalid").await.err().unwrap().to_string();
    let expected_start = format!("Error downloading {}/invalid - Could not decompress the gzip content: ", origin);
    assert!(message.starts_with(&expected_start), "{}", message);
  }

  #[tokio::test]
  async fn errors_when_larger_than_max_size() {
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&[b'a'; 10_000]).unwrap();
    let compressed = encoder.finish().unwrap();
    let compressed_len = compressed.len();
    let requests = Arc::new(AtomicUsize::new(0));
    let origin = start_test_server({
      let requests = requests.clone();
      move |path, _| {
        requests.fetch_add(1, Ordering::SeqCst);
        let mut response = match path {
          "/length" => b"200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec(),
          // more than could be allocated
          "/huge" => format!("200 OK\r\nContent-Length: {}\r\n\r\n", usize::MAX / 4).into_bytes(),
          "/chunked" => b"200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n01234\r\n5\r\n56789\r\n0\r\n\r\n".to_vec(),
          _ => format!("200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n", compressed.len()).into_bytes(),
        };
        if path == "/gzip" {
          response.extend(&compressed);
        }
        response
      }
    });
    let downloader = create_direct_downloader();
    let download = async |path: &str, max_size: usize| {
      let url = format!("{}{}", origin, path).parse().unwrap();
      let options = DownloadOptions {
        max_size: Some(max_size),
        ..Default::default()
      };
      downloader
        .download(&url, options, &AllowedHosts::any())
        .await
        .map(|file| file.unwrap().content.len())
    };
    assert!(compressed_len < 1000);
    for (path, max_size) in [
      ("/length", 9),
      ("/huge", 1000),
      ("/chunked", 9),
      ("/gzip", 9_999),
      ("/gzip", compressed_len - 1),
    ] {
      requests.store(0, Ordering::SeqCst);
      assert_eq!(
        download(path, max_size).await.unwrap_err().to_string(),
        format!("Error downloading {}{} - It is larger than the maximum of {} bytes.", origin, path, max_size)
      );
      // it's not retried
      assert_eq!(requests.load(Ordering::SeqCst), 1);
    }
    assert_eq!(download("/length", 10).await.unwrap(), 10);
    assert_eq!(download("/chunked", 10).await.unwrap(), 10);
    assert_eq!(download("/gzip", 10_000).await.unwrap(), 10_000);
  }

  #[tokio::test]
  async fn downloads_through_http_proxy() {
    // a proxy that's sent a request for an http url forwards it, so act as
    // one by responding with what was requested and the credentials provided
    let proxy_origin = start_test_server(|path, headers| {
      let authorization = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("proxy-authorization"))
        .map(|(_, value)| value.to_string())
        .unwrap_or_default();
      let body = format!("{} {}", path, authorization);
      format!("200 OK\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
    });
    let proxy = format!("http://DOMAIN\\user:p@ss w%41rd@{}", proxy_origin.strip_prefix("http://").unwrap());

    let downloader = create_downloader(NoProxy::from_string(""));
    let url = "http://example.invalid/file.wasm".parse().unwrap();
    let options = DownloadOptions {
      proxy: DownloadProxy::Url(&proxy),
      ..Default::default()
    };
    let file = downloader.download(&url, options, &AllowedHosts::any()).await.unwrap().unwrap();
    // base64 of `DOMAIN\user:p@ss w%41rd`
    assert_eq!(
      String::from_utf8(file.content).unwrap(),
      "http://example.invalid/file.wasm Basic RE9NQUlOXHVzZXI6cEBzcyB3JTQxcmQ="
    );
  }

  #[tokio::test]
  async fn only_connects_to_allowed_hosts() {
    let environment = crate::environment::TestEnvironment::new();
    let allowed_hosts = |value: &str| {
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some(value));
      environment.env_settings().allowed_hosts.value.clone()
    };
    // accepting a connection means it was connected to
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let was_connected_to = || listener.accept().is_ok();
    let address = listener.local_addr().unwrap();
    let downloader = create_downloader(NoProxy::from_string("direct.invalid"));
    let download = async |url: &str, proxy: DownloadProxy<'_>, hosts: &str| {
      let options = DownloadOptions {
        proxy,
        fail_fast: true,
        ..Default::default()
      };
      downloader
        .download(&url.parse().unwrap(), options, &allowed_hosts(hosts))
        .await
        .err()
        .unwrap()
        .to_string()
    };

    let direct_url = format!("https://{}/file", address);
    let message = download(&direct_url, DownloadProxy::Direct, "example.com").await;
    assert!(message.ends_with("127.0.0.1 is not in DPRINT_ALLOWED_HOSTS."), "{}", message);
    assert!(!was_connected_to());

    let url = "https://example.invalid/file";
    for proxy in [
      format!("http://{}", address),
      format!("https://user:pass@{}", address),
      format!("socks5://{}", address),
      address.to_string(),
    ] {
      let source = crate::utils::NpmrcProxy {
        npmrc_path: "/.npmrc".to_string(),
        setting: proxy.clone(),
      };
      for proxy in [DownloadProxy::Url(&proxy), DownloadProxy::Npmrc { url: &proxy, source: &source }] {
        let message = download(url, proxy, "example.invalid").await;
        assert!(
          message.ends_with("is not allowed because the host of its proxy (127.0.0.1) is not in DPRINT_ALLOWED_HOSTS."),
          "{}",
          message
        );
        assert!(!was_connected_to());
        // and the host of the url still needs to be allowed
        let message = download(url, proxy, "127.0.0.1").await;
        assert!(message.ends_with("example.invalid is not in DPRINT_ALLOWED_HOSTS."), "{}", message);
        assert!(!was_connected_to());
      }
    }

    // a proxy that isn't used doesn't need to be allowed
    let proxy = format!("http://{}", address);
    let message = download("https://direct.invalid/file", DownloadProxy::Url(&proxy), "direct.invalid").await;
    assert!(!message.contains("DPRINT_ALLOWED_HOSTS"), "{}", message);
    assert!(!was_connected_to());

    // nothing responds, but it's connected to once it's allowed
    let message = download(url, DownloadProxy::Url(&proxy), "example.invalid,127.0.0.1").await;
    assert!(!message.contains("DPRINT_ALLOWED_HOSTS"), "{}", message);
    assert!(was_connected_to());
  }

  #[tokio::test]
  async fn request_error_message_says_when_proxy_is_unreachable() {
    let downloader = create_downloader(NoProxy::from_string(""));
    // without retries because failing to connect is slow on some systems
    let download = async |url: &str, proxy: &str| {
      let url = url.parse().unwrap();
      let client = downloader.get_client(&url, DownloadProxy::Url(proxy), &AllowedHosts::any()).await.unwrap();
      downloader
        .inner_download(&url, DownloadOptions::default(), 0, &client)
        .await
        .err()
        .unwrap()
        .to_string()
    };

    // nothing listening at the proxy's address, both for a request
    // that's forwarded (http) and one that's tunnelled (https)
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let proxy = format!("http://user:pass@127.0.0.1:{}", port);
    for url in ["http://example.invalid/file", "https://example.invalid/file"] {
      let message = download(url, &proxy).await;
      let expected_start = format!("Error downloading {} - Could not connect to the proxy http://127.0.0.1:{}: ", url, port);
      assert!(message.starts_with(&expected_start), "{}", message);
    }

    // the proxy's host can't be resolved
    let message = download("https://example.invalid/file", "http://proxy.invalid:8080").await;
    let expected_start = "Error downloading https://example.invalid/file - Could not connect to the proxy http://proxy.invalid:8080: ";
    assert!(message.starts_with(expected_start), "{}", message);

    // same for a socks proxy
    let message = download("https://example.invalid/file", &format!("socks5://127.0.0.1:{}", port)).await;
    let expected_start = format!(
      "Error downloading https://example.invalid/file - Could not connect to the proxy socks5://127.0.0.1:{}: ",
      port
    );
    assert!(message.starts_with(&expected_start), "{}", message);

    // the proxy is reachable, but won't connect to the host
    let proxy = start_test_server(|_, _| "502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".to_string());
    assert_eq!(
      download("https://example.invalid/file", &proxy).await,
      format!(
        "Error downloading https://example.invalid/file - Could not connect to example.invalid through the proxy {}: tunnel error: unsuccessful.",
        proxy
      )
    );
  }

  #[tokio::test]
  async fn should_make_single_attempt_when_failing_fast() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let requests = Arc::new(AtomicUsize::new(0));
    let origin = start_test_server({
      let requests = requests.clone();
      move |_, _| {
        requests.fetch_add(1, Ordering::SeqCst);
        "500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
      }
    });
    let downloader = create_direct_downloader();
    let url = url::Url::parse(&format!("{origin}/file")).unwrap();

    let options = DownloadOptions {
      fail_fast: true,
      ..Default::default()
    };
    let err = downloader.download(&url, options, &AllowedHosts::any()).await.err().unwrap();
    assert_eq!(err.to_string(), format!("Error downloading {url} - 500 Internal Server Error"));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // retries otherwise
    downloader.download(&url, DownloadOptions::default(), &AllowedHosts::any()).await.err().unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1 + super::MAX_RETRIES as usize + 1);
  }

  /// Starts a server that responds to each request with the provided
  /// function's response, which is everything after the http version.
  fn start_test_server<R: Into<Vec<u8>>>(respond: impl Fn(&str, &[(String, String)]) -> R + Send + 'static) -> String {
    use std::io::BufRead;
    use std::io::Write;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
      for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
          return;
        };
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut lines = Vec::new();
        loop {
          let mut line = String::new();
          if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
          }
          lines.push(line.trim().to_string());
        }
        let Some(path) = lines.first().and_then(|line| line.split(' ').nth(1)) else {
          continue;
        };
        let headers = lines[1..]
          .iter()
          .filter_map(|line| line.split_once(": "))
          .map(|(name, value)| (name.to_string(), value.to_string()))
          .collect::<Vec<_>>();
        let response: Vec<u8> = respond(path, &headers).into();
        let status_line_end = response.iter().position(|b| *b == b'\n').unwrap() + 1;
        let (status_line, rest) = response.split_at(status_line_end);
        // the client may have given up on the request
        _ = stream.write_all(&[b"HTTP/1.1 ", status_line, b"Connection: close\r\n", rest].concat());
      }
    });
    origin
  }

  /// Creates a downloader that doesn't use the environment's proxy.
  fn create_direct_downloader() -> RealUrlDownloader {
    create_downloader(NoProxy::from_string("*"))
  }

  fn create_downloader(no_proxy: NoProxy) -> RealUrlDownloader {
    RealUrlDownloader::new(
      Default::default(),
      Arc::new(Logger::new(&LoggerOptions {
        initial_context_name: "dprint".to_string(),
        is_stdout_machine_readable: true,
        closed_stdout_exit_code: None,
        log_level: LogLevel::Silent,
      })),
      no_proxy,
      None,
    )
    .unwrap()
  }

  #[test]
  fn unsafe_ignore_cert() {
    fn create_downloader(ignore_option: Option<Vec<String>>) -> RealUrlDownloader {
      RealUrlDownloader::new(
        Default::default(),
        Arc::new(Logger::new(&LoggerOptions {
          initial_context_name: "dprint".to_string(),
          is_stdout_machine_readable: true,
          closed_stdout_exit_code: None,
          log_level: LogLevel::Silent,
        })),
        NoProxy::from_string(""),
        ignore_option.map(|value| super::UnsafelyIgnoreCertificates(Arc::new(value))),
      )
      .unwrap()
    }

    let Some(_server) = start_deno_server() else {
      return; // ignore if the person running the test suite doesn't have Deno installed
    };

    // wait for the server to start
    {
      let downloader = create_downloader(Some(vec![]));
      for i in 1..=10 {
        let result = downloader.download_no_retries_for_testing("https://localhost:8063");
        if result.is_ok() {
          break;
        } else {
          std::thread::sleep(Duration::from_millis(10 * i));
        }
      }
    }

    // allow all
    {
      let downloader = create_downloader(Some(vec![]));
      let value = downloader.download_no_retries_for_testing("https://localhost:8063").unwrap().unwrap();
      assert_eq!(value, "Hi".as_bytes().to_vec());
    }
    // right host
    {
      let downloader = create_downloader(Some(vec!["localhost".to_string()]));
      let value = downloader.download_no_retries_for_testing("https://localhost:8063").unwrap().unwrap();
      assert_eq!(value, "Hi".as_bytes().to_vec());
    }
    // right ip
    {
      let downloader = create_downloader(Some(vec!["127.0.0.1".to_string()]));
      let value = downloader.download_no_retries_for_testing("https://127.0.0.1:8063").unwrap().unwrap();
      assert_eq!(value, "Hi".as_bytes().to_vec());
    }
    // not specified host
    {
      let downloader = create_downloader(Some(vec!["google.com".to_string()]));
      let result = downloader.download_no_retries_for_testing("https://localhost:8063");
      assert!(result.is_err());
    }
    // not specified ip
    {
      let downloader = create_downloader(Some(vec!["1.1.1.1".to_string()]));
      let result = downloader.download_no_retries_for_testing("https://localhost:8063");
      assert!(result.is_err());
    }
    // not configured, error
    {
      let downloader = create_downloader(None);
      let result = downloader.download_no_retries_for_testing("https://localhost:8063");
      assert!(result.is_err());
    }
  }

  struct ChildDrop {
    child: Child,
  }

  impl Drop for ChildDrop {
    fn drop(&mut self) {
      _ = self.child.kill();
    }
  }

  fn start_deno_server() -> Option<ChildDrop> {
    let cert = "-----BEGIN CERTIFICATE-----
MIIC+zCCAeOgAwIBAgIJAOFEwE15PYGsMA0GCSqGSIb3DQEBCwUAMBQxEjAQBgNV
BAMMCWxvY2FsaG9zdDAeFw0yNTAyMDEyMzE3MzFaFw0yNjAyMDEyMzE3MzFaMBQx
EjAQBgNVBAMMCWxvY2FsaG9zdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoC
ggEBAOeJ3ccDrg9MqBblIzEg+3J4DQJP2t1jHLapX/KjFY4tj1M5m9s9tNyRYDOk
4hhrXpWcOBJ3WvAt4MBgeP0rMP84j9CCH54i58SGJ8SZcvDGODjzwBpl1kks7oAT
CyftJlcpyY+oRcAFhKNz1WLLkm6gXiz9zv8KAd+tz9zlALdoafZteYiqSSwC9JpM
rkE908pJGvVkcpXZyQSxtNasB8W8Be3ZDj05z/dOugNtjssQqw3eGZlIFuIHrWmE
qvnz+VELd+14SgxWidf4QTtfvl1PFDbwysGBdu0sGeNnROTS9gILQDeIH4pbhk6z
L+HPAFYEONJuUTkbH+CQVcHw4BsCAwEAAaNQME4wHQYDVR0OBBYEFODfoAzFiSif
wMW//zOVH9cL8y/RMB8GA1UdIwQYMBaAFODfoAzFiSifwMW//zOVH9cL8y/RMAwG
A1UdEwQFMAMBAf8wDQYJKoZIhvcNAQELBQADggEBAEWXZTIvSObeigjVzQVLiu94
7J5e9ab6MCMsEoj0+F5ZoTnPqYyvp7wyTARZXw84xxKMink0MF9PZzQj7QgTaPJf
G44K4GihZIPcSe0dZ9xZ3xdOmZAVG7zG3JLr/z+Ii2QcWfFB+SrqXVMHtXQtpCo7
W+y72MIkho2wTcuZWNB+cPQXZIILVXFMrB+6zLFjg9+TwcBgnAZhmstZqw4E8FZN
DdxDL9/wuh+uAGgx5pLnpL8aeZoIiDl+FiQ3tI3YU/EE6YC0Q6ky1t1psOwsEWyr
p6EkSRnEWbe+XxT71f2xHp1HbA7CZoiQnN4yU3UPQEIfMq3zFJYKnlc9CRmHgns=
-----END CERTIFICATE-----
";
    let key = "-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQDnid3HA64PTKgW
5SMxIPtyeA0CT9rdYxy2qV/yoxWOLY9TOZvbPbTckWAzpOIYa16VnDgSd1rwLeDA
YHj9KzD/OI/Qgh+eIufEhifEmXLwxjg488AaZdZJLO6AEwsn7SZXKcmPqEXABYSj
c9Viy5JuoF4s/c7/CgHfrc/c5QC3aGn2bXmIqkksAvSaTK5BPdPKSRr1ZHKV2ckE
sbTWrAfFvAXt2Q49Oc/3TroDbY7LEKsN3hmZSBbiB61phKr58/lRC3fteEoMVonX
+EE7X75dTxQ28MrBgXbtLBnjZ0Tk0vYCC0A3iB+KW4ZOsy/hzwBWBDjSblE5Gx/g
kFXB8OAbAgMBAAECggEBAJeqblS7q1uoOf7tT3USBsN/sf3Osy4LizZ3kjsM6sS8
QUMh3F7rd7p3m82YduXKByX3M5+dATuMwckiKH6luS2lLkdFxVI/yROpUQlt/qWL
Ii7kM/TWulwqi3vnfYpExLWZ0MdCUZYrxyuOZ7uUX7IJaEcOZnYXZwzO/PbUJvj7
tGAOwIDHe9e/FYPbTQSErkbMui5loyloL6K7R/RKQWxcB3iWHNutdceXr8EdwiBw
Ac2LYkt4f+vkm2/8dIfwIwxvjNSBzl/AHYRGJbWbrrP4J7VKJyBn0mdgnPy4+BfM
RJIUJMRrYFCu3GPtC2IvEUsUJk7dVZ+HUxVYEQyXM5ECgYEA9AF1eh+S+WT5TUTI
iSgVUyNg1yFAb6hggCdAH1BmfvwZfWmyLL4WPrjAgSdls88J/HvJWyrLQlhk9Z0U
5JkKuClNYEFwTYmhvMVQ7mFDfsxUfUURvKSOjTaS5iI/z5jGB4R5DrxAgRkgoz3/
KHwi3hOPErrXA57IaCZw+FEeWEMCgYEA8uuFpbyW+hnTvljPHeC0gs1IBLGxCn0m
/AELmFRvTaCwHN/VrOtOU+SsY3f8meS9DRqlcG6aJkxvzRD2QcgOEn0dtP2KTEFC
/sTbolUw9QVP/IujAHpB6pUuCGxELcAYSJmzqpl4pSOG126a84OX/igda3zF51gp
BLWvVeASp0kCgYEAnJP/FdIDF4TDMeFMqi8NmB8guow89CnhWvtU+4M1cpFFriPQ
UUPdtHwMFBT6/2qBZwLsUFNiwX1FtBML4DGRHmJqo7T6YtdJ8X/REldZ35kxMn3L
Bvm1/Eoj9AfQWOAZW6OXp2wIHI/KUNas0QbvvQBiFEvPRCR1R9g7MC2lwk8CgYEA
koWxZVitkEmHyKZ0t0bUWplLuVkcuoDmxNY0kjtLr30e/SueDOEZq8yglpbHDGRG
C+NoqrprzHIKdZynjOIIauqAwqyzgG9U46sF95J/Jyt/JYtsVFtp6v70dywmq5nU
i+X50wsjFCirqsISQJO9WBYGONFX5cTtaOPV0GyJk9ECgYBJtfhIdA+DagWWe0kF
ejEnS6W1Hid3gK0vnDVL6Fws3GXSxifw+XeI+LzOFCHovc6eExWF1qxyRDwi96l3
SUHki7X8yemi+g10U4xJWZcQkbkivDuGLopt87f1BHmy/1O2pFmMwh7+cVQIpm1l
kGUMOx8j0U5fU8eSLECGi0FxBA==
-----END PRIVATE KEY-----
";
    let result = Command::new("deno")
      .args([
        "eval".to_string(),
        format!("Deno.serve({{ port: 8063, cert: `{cert}`, key: `{key}` }}, req => new Response('Hi'));"),
      ])
      .stderr(Stdio::null())
      .stdout(Stdio::null())
      .spawn();
    match result {
      Ok(child) => Some(ChildDrop { child }),
      Err(err) => {
        if err.kind() == ErrorKind::NotFound {
          return None;
        } else {
          panic!("Failed running Deno: {:#}", err);
        }
      }
    }
  }
}
