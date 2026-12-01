use url::Url;

/// A host or the subdomains of a domain that a url's host is compared to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
  /// Any host, which isn't parsed because not everything supports it.
  Any,
  /// Only this host.
  Exact(String),
  /// The subdomains of this domain at any depth, but not itself (`*.example.com`).
  Subdomains(String),
}

impl HostPattern {
  /// Parses a host, or a domain with a leading `*.` for its subdomains, which is
  /// `None` when it isn't one (see `parse_host`). The whitespace around it is
  /// ignored, and so is the case.
  ///
  /// IMPORTANT: Anything else fails instead of matching something else, because
  /// it may be a value of a newer version of dprint that matches less (ex.
  /// `!github.com`).
  pub fn parse(value: &str) -> Option<Self> {
    let value = value.trim();
    match value.strip_prefix("*.") {
      Some(domain) => match url::Host::parse(&parse_host(domain)?).ok()? {
        url::Host::Domain(domain) => Some(HostPattern::Subdomains(domain)),
        // an IP address doesn't have subdomains
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => None,
      },
      None => parse_host(value).map(HostPattern::Exact),
    }
  }

  pub fn matches(&self, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
      return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    match self {
      HostPattern::Any => true,
      HostPattern::Exact(expected_host) => host == *expected_host,
      HostPattern::Subdomains(domain) => host
        .strip_suffix(domain.as_str())
        .and_then(|prefix| prefix.strip_suffix('.'))
        .is_some_and(|subdomain| !subdomain.is_empty()),
    }
  }
}

/// Parses a host as it's compared to the host of a url, which is `None` when it
/// isn't a host name (letters, digits, hyphens, underscores, and dots between
/// them, like the host of a url may have) or an IP address (an IPv6 one in
/// brackets). A dot at the end is ignored, but not one at the start because that
/// may be meant to match subdomains (ex. like in `NO_PROXY`).
fn parse_host(value: &str) -> Option<String> {
  let value = value.trim_end_matches('.').to_ascii_lowercase();
  let is_ip_v6 = value.starts_with('[');
  let is_host_name = value.split('.').all(|label| !label.is_empty())
    && value
      .chars()
      .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'));
  if !is_ip_v6 && !is_host_name {
    return None;
  }
  // it's in the form of the host of a url (ex. an IPv4 address written another way)
  let host = url::Host::parse(&value).ok()?;
  (matches!(host, url::Host::Ipv6(_)) == is_ip_v6).then(|| host.to_string())
}

#[cfg(test)]
mod test {
  use pretty_assertions::assert_eq;

  use super::*;

  #[test]
  fn should_parse() {
    let exact = |host: &str| Some(HostPattern::Exact(host.to_string()));
    let subdomains = |domain: &str| Some(HostPattern::Subdomains(domain.to_string()));
    for (value, expected) in [
      ("npm.example.com", exact("npm.example.com")),
      (" NPM.example-1.com. ", exact("npm.example-1.com")),
      ("localhost", exact("localhost")),
      ("127.1", exact("127.0.0.1")),
      ("[0:0::1]", exact("[::1]")),
      // a url's host may have an underscore
      ("NPM_registry.corp", exact("npm_registry.corp")),
      ("*.example.com", subdomains("example.com")),
      (" *.Example.com. ", subdomains("example.com")),
      ("*.com", subdomains("com")),
    ] {
      assert_eq!(HostPattern::parse(value), expected, "{}", value);
    }
    for value in [
      "",
      ".",
      // not supported everywhere
      "*",
      "*.",
      "**",
      "*.*",
      "*.*.example.com",
      "*example.com",
      "a.*",
      "a.*.com",
      "a-*.example.com",
      ".example.com",
      "*..example.com",
      "* .example.com",
      "*.127.0.0.1",
      "*.0.0.1",
      "*.[::1]",
      // ex. a syntax of a newer version of dprint that matches less
      "!github.com",
      "github.com/dprint",
      "https://npm.example.com/",
      "npm.example.com:8080",
      "npm..example.com",
      "b\u{fc}cher.example",
      "[::1",
      "[example.com]",
    ] {
      assert_eq!(HostPattern::parse(value), None, "{}", value);
    }
  }

  #[test]
  fn should_match() {
    for (pattern, matches, not_matches) in [
      (
        "example.com",
        vec!["https://example.com", "https://EXAMPLE.com.:8443/path", "http://user:pass@example.com"],
        vec![
          "https://sub.example.com",
          "https://notexample.com",
          "https://example.com.other.com",
          "https://example.com@other.com",
          "https://other.com/example.com",
          "https://com",
        ],
      ),
      (
        "*.example.com",
        vec!["https://sub.example.com", "https://SUB.example.com.", "https://a.b.example.com"],
        vec![
          "https://example.com",
          "https://example.com.",
          "https://notexample.com",
          "https://sub.notexample.com",
          "https://sub.example.com.other.com",
          "https://sub.example.com@other.com",
        ],
      ),
      ("127.0.0.1", vec!["https://127.0.0.1", "https://127.1"], vec!["https://127.0.0.2"]),
      ("[::1]", vec!["https://[::1]", "https://[0:0::1]:443"], vec!["https://[::2]"]),
    ] {
      let host_pattern = HostPattern::parse(pattern).unwrap();
      for url in matches {
        assert!(host_pattern.matches(&Url::parse(url).unwrap()), "{} {}", pattern, url);
      }
      for url in not_matches {
        assert!(!host_pattern.matches(&Url::parse(url).unwrap()), "{} {}", pattern, url);
        assert!(HostPattern::Any.matches(&Url::parse(url).unwrap()), "{}", url);
      }
    }
    assert!(!HostPattern::Any.matches(&Url::parse("data:text/plain,a").unwrap()));
  }
}
