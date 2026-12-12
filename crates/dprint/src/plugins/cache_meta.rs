use std::path::PathBuf;
use std::time::SystemTime;

use serde::Deserialize;
use serde::Serialize;

use dprint_core::plugins::FileMatchingInfo;

use super::implementations::WASM_CACHE_VERSION;
use super::implementations::get_process_plugin_platform;
use crate::environment::Environment;
use crate::plugins::ReceivedPluginInfo;
use crate::utils::FastInsecureHasher;
use crate::utils::PluginKind;
use std::hash::Hasher;

#[derive(Debug, thiserror::Error)]
pub enum WritePluginCacheMetaError {
  #[error(transparent)]
  Json(#[from] serde_json::Error),
  #[error(transparent)]
  Io(#[from] std::io::Error),
}

/// Bumped when the on-disk cache layout or meta format changes in a way that
/// should invalidate existing entries. Folded into each entry's signature so a
/// bump simply orphans old entries (they stay on disk until `clear-cache`)
/// rather than busting the whole cache.
const PLUGIN_CACHE_SCHEMA_VERSION: usize = 11;

/// Size + modification time of a local file, captured at setup. A cache hit
/// requires every stamp to still match (cheap stat, no read/hash).
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalStamp {
  pub path: String,
  pub len: u64,
  pub modified_ms: u64,
}

/// Sidecar describing a single cached plugin. Lives next to its artifact at
/// `plugins/<hash>.json`, where `<hash>` is derived from the plugin's source
/// (see [`entry_hash`]). Replaces the old global `plugin-cache-manifest.json`
/// so changing one plugin never rewrites state for the others.
///
/// IMPORTANT: Another version of dprint with the same cache signature (see
/// `current_signature`) may rewrite this (see `store_file_matching_info`),
/// which drops a field it doesn't know. So a new field must be safe when it's
/// missing (ex. a missing `npm_executable_checksum` has the plugin set up
/// again), or `PLUGIN_CACHE_SCHEMA_VERSION` is raised for it.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCacheMeta {
  /// The cache key this entry was stored under (e.g. `remote:<url>`). Compared
  /// against the looked-up key to reject the astronomically unlikely event of
  /// two distinct sources hashing to the same filename.
  pub source: String,
  /// Identifies the toolchain/arch the artifact was built for. Correctness is
  /// already enforced by folding this into the entry's hash (a change produces a
  /// fresh filename); this stored copy isn't read today, but is retained so a
  /// future cleanup pass could identify entries left by an old toolchain, and to
  /// keep the sidecar self-describing.
  pub signature: String,
  pub plugin_kind: PluginKind,
  /// Created time in *seconds* since epoch. Recorded for human inspection of the
  /// sidecar only — nothing reads it today (kept in case a future cleanup pass
  /// wants an age signal).
  pub created_time: u64,
  pub info: ReceivedPluginInfo,
  /// Executable path relative to the plugin's extract dir. Process plugins only.
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub executable_sub_path: Option<String>,
  /// The command in the process plugin's manifest file to run instead of its
  /// executable, whose `./` items are in the plugin's extract dir.
  ///
  /// The plugin can't run without it, so `PLUGIN_CACHE_SCHEMA_VERSION` was
  /// raised for it (see above).
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub process_command: Option<Vec<String>>,
  /// Executable path relative to the npm cache dir. Only for process plugins
  /// whose executable is in a per-platform npm package, which is run in place
  /// instead of being extracted into the plugin's own directory.
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub npm_executable_sub_path: Option<String>,
  /// Checksum of the tarball of the per-platform npm package the executable at
  /// `npm_executable_sub_path` is in. The package's directory in the npm cache
  /// is shared, so a cache hit requires it to still be this tarball's.
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub npm_executable_checksum: Option<String>,
  /// Path of the executable. Only for process plugins resolved from
  /// node_modules whose executable is in a per-platform npm package there. A
  /// cache hit requires it to still be where the executable resolves to.
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub node_modules_executable_path: Option<String>,
  /// The checksum of the files of a local process plugin that's referenced
  /// without a checksum, which an editor approves running (see
  /// `PluginCache::local_process_plugin_checksum`).
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub executable_checksum: Option<String>,
  /// Modification stamps for the local source file(s). Present only for local
  /// sources, where edits must invalidate the cache; absent for content-pinned
  /// remote and versioned-npm sources, whose mere presence is a cache hit.
  #[serde(skip_serializing_if = "Option::is_none", default)]
  pub local_stamps: Option<Vec<LocalStamp>>,
  /// The files the plugin matched the last time an editor resolved each
  /// config file with it (the most recent first), which an editor uses to know
  /// what a config file formats before its plugins can be used (ex. the user
  /// needs to approve them). It's for each config file because what a plugin
  /// matches may depend on its configuration (ex. the extensions of the exec
  /// plugin's commands).
  #[serde(skip_serializing_if = "Vec::is_empty", default)]
  pub config_file_matching: Vec<ConfigFileMatching>,
}

/// The files a plugin matched when an editor resolved a config file with it.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConfigFileMatching {
  /// Identifies the config file (ex. its url).
  pub config: String,
  pub file_matching: FileMatchingInfo,
}

impl PluginCacheMeta {
  /// The on-disk file path of this entry's artifact: the compiled module for
  /// wasm plugins, or the executable within the extract dir for process plugins.
  pub fn artifact_file_path(&self, hash: &str, environment: &impl Environment) -> PathBuf {
    match self.plugin_kind {
      PluginKind::Wasm => wasm_artifact_path(hash, environment),
      PluginKind::Process => {
        if let Some(path) = &self.node_modules_executable_path {
          PathBuf::from(path)
        } else if let Some(sub_path) = &self.npm_executable_sub_path {
          npm_cache_dir(environment).join(sub_path)
        } else {
          let sub_path = self.executable_sub_path.as_deref().unwrap_or_default();
          process_dir_path(hash, environment).join(sub_path)
        }
      }
    }
  }
}

/// The signature folded into every cache key + stored in each entry. A change
/// here means existing artifacts are no longer valid for this machine/build, so
/// they get a fresh hash; the now-unreferenced old files stay on disk until
/// `clear-cache`.
pub fn current_signature(environment: &impl Environment) -> String {
  // `wasm_cache_key` already covers cpu arch, rustc version and wasmtime's
  // precompile compatibility (cpu features etc.); the process plugin platform
  // distinguishes musl/glibc/etc for process plugins. Process plugins technically don't care
  // about the wasm bits, but folding everything in keeps the key kind-agnostic
  // (so we can hash before resolving an npm plugin's kind) at the cost of a
  // rare, cheap re-extract on a dprint upgrade and, in a cache directory shared
  // across machines with different cpu features, an extracted copy per variant.
  format!(
    "{}-{}-{}-{}",
    PLUGIN_CACHE_SCHEMA_VERSION,
    WASM_CACHE_VERSION,
    environment.wasm_cache_key(),
    get_process_plugin_platform(environment),
  )
}

/// Hashes a plugin's cache key (e.g. `remote:<url>`) together with the current
/// signature (see `current_signature`) into the stable, opaque filename stem used for its sidecar and
/// artifact. Folding the signature in means different arches/toolchains get
/// distinct files and can coexist in a shared cache dir.
pub fn entry_hash(cache_key: &str, signature: &str) -> String {
  let mut hasher = FastInsecureHasher::default();
  hasher.write(signature.as_bytes());
  hasher.write(&[0]);
  hasher.write(cache_key.as_bytes());
  format!("{:016x}", hasher.finish())
}

/// Reads the sidecar for `hash`. Returns `None` if it's missing or unparseable
/// (treated as a cache miss — the caller re-sets-up and overwrites).
pub fn read_meta(hash: &str, environment: &impl Environment) -> Option<PluginCacheMeta> {
  let text = environment.read_file(meta_path(hash, environment)).ok()?;
  serde_json::from_str(&text).ok()
}

pub fn write_meta(hash: &str, meta: &PluginCacheMeta, environment: &impl Environment) -> Result<(), WritePluginCacheMetaError> {
  let serialized = serde_json::to_string(meta)?;
  Ok(environment.atomic_write_file_bytes(meta_path(hash, environment), serialized.as_bytes())?)
}

/// Removes an entry's sidecar and artifact(s). Kind-agnostic: deletes the meta
/// json, the wasm artifact, and the process extract dir, ignoring whichever
/// don't exist.
pub fn remove_entry(hash: &str, environment: &impl Environment) {
  let _ = environment.remove_file(meta_path(hash, environment));
  let _ = environment.remove_file(wasm_artifact_path(hash, environment));
  environment.try_remove_dir_all(process_dir_path(hash, environment));
}

/// Converts a modification time to milliseconds since the unix epoch for stable
/// serialization. Saturates to 0 for the (pre-epoch) edge case.
pub fn to_unix_millis(time: SystemTime) -> u64 {
  time.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn plugins_dir(environment: &impl Environment) -> PathBuf {
  environment.get_cache_dir().join("plugins")
}

/// Directory npm packages are extracted into.
pub fn npm_cache_dir(environment: &impl Environment) -> PathBuf {
  environment.get_cache_dir().join("npm")
}

/// Destination for a wasm plugin's compiled artifact.
pub fn wasm_artifact_path(hash: &str, environment: &impl Environment) -> PathBuf {
  plugins_dir(environment).join(format!("{hash}.cwasm"))
}

/// Destination directory a process plugin is extracted into.
pub fn process_dir_path(hash: &str, environment: &impl Environment) -> PathBuf {
  plugins_dir(environment).join(hash)
}

fn meta_path(hash: &str, environment: &impl Environment) -> PathBuf {
  plugins_dir(environment).join(format!("{hash}.json"))
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironment;
  use pretty_assertions::assert_eq;

  fn make_meta(signature: &str) -> PluginCacheMeta {
    PluginCacheMeta {
      source: "remote:https://example.com/test.wasm".to_string(),
      signature: signature.to_string(),
      plugin_kind: PluginKind::Wasm,
      created_time: 123,
      info: ReceivedPluginInfo {
        name: "test-plugin".to_string(),
        version: "0.1.0".to_string(),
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

  #[test]
  fn should_roundtrip_meta() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all(plugins_dir(&environment)).unwrap();
    let meta = make_meta(&current_signature(&environment));
    write_meta("abc123", &meta, &environment).unwrap();
    assert_eq!(read_meta("abc123", &environment), Some(meta));
  }

  #[test]
  fn read_meta_is_none_for_missing_or_corrupt() {
    let environment = TestEnvironment::new();
    assert_eq!(read_meta("missing", &environment), None);
    environment.mk_dir_all(plugins_dir(&environment)).unwrap();
    environment.write_file(&plugins_dir(&environment).join("bad.json"), "{ not json").unwrap();
    assert_eq!(read_meta("bad", &environment), None);
  }

  #[test]
  fn remove_entry_deletes_meta_and_both_artifact_forms() {
    let environment = TestEnvironment::new();
    let dir = plugins_dir(&environment);
    environment.mk_dir_all(&dir).unwrap();
    write_meta("h", &make_meta("sig"), &environment).unwrap();
    environment.write_file(&wasm_artifact_path("h", &environment), "compiled").unwrap();
    environment.mk_dir_all(process_dir_path("h", &environment)).unwrap();
    environment.write_file(&process_dir_path("h", &environment).join("exe"), "bin").unwrap();

    remove_entry("h", &environment);

    assert!(read_meta("h", &environment).is_none());
    assert!(!environment.path_exists(&wasm_artifact_path("h", &environment)));
    assert!(!environment.path_exists(&process_dir_path("h", &environment)));
  }
}
