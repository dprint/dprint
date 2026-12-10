use std::fmt;

use url::Url;

use super::NpmSpecifier;
use crate::environment::CanonicalizedPathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PluginKind {
  Process,
  Wasm,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PathSource {
  /// From the local file system.
  Local(LocalPathSource),
  /// From the internet.
  Remote(RemotePathSource),
  /// From an npm package.
  Npm(NpmPathSource),
}

impl PathSource {
  pub fn new_local(path: CanonicalizedPathBuf) -> PathSource {
    PathSource::Local(LocalPathSource { path })
  }

  pub fn new_remote(url: Url) -> PathSource {
    PathSource::Remote(RemotePathSource { url })
  }

  #[cfg(test)]
  pub fn new_remote_from_str(url: &str) -> PathSource {
    PathSource::Remote(RemotePathSource { url: Url::parse(url).unwrap() })
  }

  pub fn new_npm(specifier: NpmSpecifier, base_dir: Option<CanonicalizedPathBuf>) -> PathSource {
    PathSource::Npm(NpmPathSource { specifier, base_dir })
  }

  pub fn is_local(&self) -> bool {
    match self {
      PathSource::Local(_) => true,
      PathSource::Remote(_) | PathSource::Npm(_) => false,
    }
  }

  #[cfg(test)]
  pub fn is_remote(&self) -> bool {
    match self {
      PathSource::Remote(_) => true,
      PathSource::Local(_) | PathSource::Npm(_) => false,
    }
  }

  pub fn parent(&self) -> PathSource {
    match self {
      PathSource::Local(local) => {
        if let Some(parent) = local.path.parent() {
          PathSource::new_local(parent)
        } else {
          PathSource::new_local(local.path.clone())
        }
      }
      PathSource::Remote(remote) => {
        let mut parent_url = remote.url.join("./").expect("Expected to be able to go back a directory in the url.");
        parent_url.set_query(None);
        PathSource::new_remote(parent_url)
      }
      PathSource::Npm(_) => self.clone(),
    }
  }

  pub fn maybe_local_path(&self) -> Option<&CanonicalizedPathBuf> {
    match self {
      PathSource::Local(local) => Some(&local.path),
      PathSource::Remote(_) | PathSource::Npm(_) => None,
    }
  }

  #[cfg(test)]
  pub fn unwrap_local(&self) -> LocalPathSource {
    if let PathSource::Local(local_path_source) = self {
      local_path_source.clone()
    } else {
      panic!("Attempted to unwrap a path source as local that was not local.");
    }
  }

  #[cfg(test)]
  pub fn unwrap_remote(&self) -> RemotePathSource {
    if let PathSource::Remote(remote_path_source) = self {
      remote_path_source.clone()
    } else {
      panic!("Attempted to unwrap a path source as remote that was not remote.");
    }
  }

  pub fn display(&self) -> String {
    match self {
      PathSource::Local(local) => local.path.display().to_string(),
      PathSource::Remote(remote) => remote.url.to_string(),
      PathSource::Npm(npm) => npm.specifier.display(),
    }
  }

  /// Whether this is the executable of a process plugin on the file system,
  /// which is run in place instead of being set up from a plugin file.
  pub fn is_local_executable(&self) -> bool {
    match self {
      PathSource::Local(local) => is_executable_path(local.path.as_ref()),
      PathSource::Remote(_) | PathSource::Npm(_) => false,
    }
  }

  pub fn plugin_kind(&self) -> Option<PluginKind> {
    fn plugin_kind_from_path(path: &std::path::Path) -> Option<PluginKind> {
      if is_executable_path(path) {
        return Some(PluginKind::Process);
      }
      let ext = path.extension()?.to_str()?;
      plugin_kind_from_ext(ext)
    }

    fn plugin_kind_from_str(s: &str) -> Option<PluginKind> {
      let (_, ext) = s.rsplit_once('.')?;
      plugin_kind_from_ext(ext)
    }

    fn plugin_kind_from_ext(ext: &str) -> Option<PluginKind> {
      if ext.eq_ignore_ascii_case("wasm") {
        Some(PluginKind::Wasm)
      } else if ext.eq_ignore_ascii_case("json") {
        Some(PluginKind::Process)
      } else {
        None
      }
    }

    match self {
      PathSource::Npm(npm) => Some(npm.specifier.plugin_kind()),
      PathSource::Local(local) => plugin_kind_from_path(local.path.as_ref()),
      PathSource::Remote(remote) => plugin_kind_from_str(remote.url.path()),
    }
  }
}

impl fmt::Display for PathSource {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    write!(
      f,
      "{}",
      match self {
        PathSource::Local(local) => local.path.to_string_lossy().to_string(),
        PathSource::Remote(remote) => remote.url.to_string(),
        PathSource::Npm(npm) => npm.specifier.display(),
      }
    )
  }
}

/// Gets whether a local plugin path is an executable, which is one with an
/// `.exe` extension or, except on Windows, without an extension (ex.
/// `/nix/store/<hash>-dprint-plugin-exec/bin/dprint-plugin-exec`).
///
/// IMPORTANT: Windows runs `<path>.exe` for a path without an extension when
/// there is one, so that wouldn't be the file that's checked and approved.
fn is_executable_path(path: &std::path::Path) -> bool {
  match path.extension() {
    Some(ext) => ext.eq_ignore_ascii_case("exe"),
    None => !cfg!(windows) && path.file_name().is_some(),
  }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocalPathSource {
  pub path: CanonicalizedPathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemotePathSource {
  pub url: Url,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NpmPathSource {
  pub specifier: NpmSpecifier,
  /// The directory containing the config file that referenced this npm plugin.
  /// Used as the starting point for node_modules resolution.
  pub base_dir: Option<CanonicalizedPathBuf>,
}

#[cfg(test)]
mod tests {
  use super::*;
  use url::Url;

  #[test]
  fn should_not_change_how_a_config_file_is_shown() {
    // IMPORTANT: This is how a remote or npm config file is stored in the approvals file (see `EditorApprovals`),
    // which every version makes the same way.
    let source = PathSource::new_remote(Url::parse("https://Example.COM/a/../dprint.json?b=1").unwrap());
    assert_eq!(source.display(), "https://example.com/dprint.json?b=1");
    let specifier = crate::utils::parse_npm_specifier("npm:@scope/config@1.2.3/dprint.json").unwrap().specifier;
    assert_eq!(PathSource::new_npm(specifier, None).display(), "npm:@scope/config@1.2.3/dprint.json");
    let specifier = crate::utils::parse_npm_specifier("npm:config").unwrap().specifier;
    assert_eq!(PathSource::new_npm(specifier, None).display(), "npm:config");
    let source = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/project/.config/dprint.json"));
    assert_eq!(source.display(), std::path::Path::new("/project/.config/dprint.json").display().to_string());
  }

  #[test]
  fn should_get_plugin_kind_of_local_executable() {
    let get = |path: &str| {
      let source = PathSource::new_local(CanonicalizedPathBuf::new_for_testing(path));
      (source.plugin_kind(), source.is_local_executable())
    };
    if cfg!(windows) {
      assert_eq!(get("/bin/dprint-plugin-exec"), (None, false));
    } else {
      assert_eq!(get("/bin/dprint-plugin-exec"), (Some(PluginKind::Process), true));
    }
    assert_eq!(get("/bin/dprint-plugin-exec.exe"), (Some(PluginKind::Process), true));
    assert_eq!(get("/bin/dprint-plugin-exec.EXE"), (Some(PluginKind::Process), true));
    assert_eq!(get("/plugins/plugin.json"), (Some(PluginKind::Process), false));
    assert_eq!(get("/plugins/plugin.wasm"), (Some(PluginKind::Wasm), false));
    assert_eq!(get("/plugins/plugin.zip"), (None, false));
    // a remote one is never an executable
    let source = PathSource::new_remote_from_str("https://example.com/dprint-plugin-exec");
    assert_eq!((source.plugin_kind(), source.is_local_executable()), (None, false));
  }

  #[test]
  fn should_get_parent_for_url() {
    let source = PathSource::new_remote(Url::parse("https://dprint.dev/test/test.json").unwrap());
    let parent = source.parent();
    assert_eq!(parent, PathSource::new_remote(Url::parse("https://dprint.dev/test/").unwrap()))
  }

  #[test]
  fn should_get_parent_for_file_path() {
    let source = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/test/test/asdf.json"));
    let parent = source.parent();
    assert_eq!(parent, PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/test/test")))
  }

  #[test]
  fn should_get_parent_for_root_dir_file() {
    let source = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/test.json"));
    let parent = source.parent();
    assert_eq!(parent, PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")))
  }

  #[test]
  fn should_get_parent_for_root_dir() {
    let source = PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/"));
    let parent = source.parent();
    assert_eq!(parent, PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")))
  }
}
