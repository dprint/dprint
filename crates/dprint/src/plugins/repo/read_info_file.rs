use jsonc_parser::JsonArray;
use jsonc_parser::JsonObject;
use jsonc_parser::JsonValue;
use jsonc_parser::parse_to_value;
use url::Url;

use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::plugins::PluginNpmInfo;
use crate::plugins::ResolveNpmLatestOptions;
use crate::plugins::ResolveNpmPluginError;
use crate::plugins::ResolvedNpmPlugin;
use crate::utils::DownloadError;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use crate::utils::PluginKind;

#[derive(Debug, thiserror::Error)]
pub enum ReadInfoFileError {
  #[error(transparent)]
  Download(#[from] DownloadError),
  #[error(transparent)]
  InvalidUrl(#[from] url::ParseError),
  #[error(transparent)]
  Utf8(#[from] std::string::FromUtf8Error),
  #[error(transparent)]
  JsonParse(#[from] jsonc_parser::errors::ParseError),
  #[error(transparent)]
  ParseInt(#[from] std::num::ParseIntError),
  #[error("Expected object in root element.")]
  ExpectedRootObject,
  #[error("Could not find schema version.")]
  MissingSchemaVersion,
  #[error(
    "Cannot handle schema version {actual}. Expected {expected}. This might mean your dprint CLI version is old and isn't able to get the latest information."
  )]
  UnsupportedSchemaVersion { actual: u32, expected: u8 },
  #[error("Could not find plugin system schema version.")]
  MissingPluginSystemSchemaVersion,
  #[error("Could not find latest plugins array.")]
  MissingLatestArray,
  #[error("Expected an object in the latest array.")]
  ExpectedPluginObject,
  #[error("Unexpected non-string in {key} array.")]
  NonStringArrayItem { key: String },
  #[error("Could not find string: {name}")]
  MissingString { name: String },
  #[error("Could not find array: {name}")]
  MissingArray { name: String },
}

// note: these don't derive `Eq` because `serde_json::Value` isn't `Eq`

#[derive(PartialEq, Debug)]
pub struct InfoFile {
  pub plugin_system_schema_version: u32,
  pub latest_plugins: Vec<InfoFilePluginInfo>,
}

#[derive(PartialEq, Debug, Clone)]
pub struct InfoFilePluginInfo {
  /// The name the plugin reports about itself, which is what identifies the
  /// plugin (ex. for telling whether a config file already has it).
  pub name: String,
  /// The name to show the user in place of `name`, which isn't always something
  /// they'd recognize the plugin by (ex. `g-plane/malva` for `dprint_plugin_malva`).
  pub display_name: Option<String>,
  pub version: String,
  pub url: String,
  pub config_key: Option<String>,
  pub file_extensions: Vec<String>,
  pub file_names: Vec<String>,
  pub config_excludes: Vec<String>,
  pub checksum: Option<String>,
  /// Whether the plugin formats a file it matches in addition to the plugin
  /// that claims it. Only used by `dprint init`, which doesn't let an additive
  /// plugin's file matching stop another plugin from being pre-selected. The
  /// CLI gets this from the plugin itself when formatting.
  pub additive: bool,
  /// Whether `dprint init` should leave the plugin out of its pre-selection.
  /// It's still offered in the picker, but it's never suggested and never
  /// claims a file type away from a plugin that would be.
  pub never_preselect: bool,
  /// The npm package the plugin is published to. When present, the CLI writes
  /// an npm specifier into config files instead of the plugin's url.
  pub npm: Option<PluginNpmInfo>,
  /// Config to insert into the plugin's config block on `dprint init`.
  pub default_config: Option<serde_json::Value>,
  /// Config fragments that `dprint init` merges into the plugin's config block
  /// when their files are found in the current directory (ex. wiring up a
  /// `dprint-plugin-exec` command for a matched file type).
  pub config_items: Vec<InfoFileConfigItem>,
}

#[derive(PartialEq, Debug, Clone)]
pub struct InfoFileConfigItem {
  pub file_extensions: Vec<String>,
  pub file_names: Vec<String>,
  pub config: serde_json::Value,
}

impl InfoFilePluginInfo {
  /// The name to show the user for this plugin.
  pub fn display_name(&self) -> &str {
    self.display_name.as_deref().unwrap_or(&self.name)
  }

  /// Resolves this plugin's npm package from the registry, when the info file
  /// says it's distributed on npm. `None` means it isn't, so its url is what
  /// belongs in a config file.
  pub async fn resolve_npm(
    &self,
    downloader: &Downloader<impl Environment>,
    options: ResolveNpmLatestOptions,
  ) -> Option<Result<ResolvedNpmPlugin, ResolveNpmPluginError>> {
    Some(self.npm.as_ref()?.resolve_latest(downloader, self.plugin_kind(), options).await)
  }

  pub fn is_wasm(&self) -> bool {
    self.url.to_lowercase().ends_with(".wasm")
  }

  /// Whether the plugin's file is a wasm or a process plugin.
  pub fn plugin_kind(&self) -> PluginKind {
    if self.is_wasm() { PluginKind::Wasm } else { PluginKind::Process }
  }

  pub fn full_url(&self) -> String {
    if let Some(checksum) = &self.checksum {
      return format!("{}@{}", self.url, checksum);
    }
    self.url.to_string()
  }

  pub fn full_url_no_wasm_checksum(&self) -> String {
    if self.is_wasm() { self.url.to_string() } else { self.full_url() }
  }
}

const SCHEMA_VERSION: u8 = 4;
pub const REMOTE_INFO_URL: &str = "https://plugins.dprint.dev/info.json";

pub async fn read_info_file(downloader: &Downloader<impl Environment>) -> Result<InfoFile, ReadInfoFileError> {
  let (_, info_file) = downloader
    .download_file_err_404(&Url::parse(REMOTE_INFO_URL)?, DownloadOptions::default())
    .await?;
  let info_text = String::from_utf8(info_file.content)?;
  let json_value = parse_to_value(&info_text, &Default::default())?;
  let mut obj = match json_value {
    Some(JsonValue::Object(obj)) => obj,
    _ => return Err(ReadInfoFileError::ExpectedRootObject),
  };

  // check schema version
  let schema_version = match obj.take_number("schemaVersion") {
    Some(value) => value.parse::<u32>()?,
    _ => return Err(ReadInfoFileError::MissingSchemaVersion),
  };
  if schema_version != SCHEMA_VERSION as u32 {
    return Err(ReadInfoFileError::UnsupportedSchemaVersion {
      actual: schema_version,
      expected: SCHEMA_VERSION,
    });
  }

  // get plugin system version
  let plugin_system_schema_version = match obj.take_number("pluginSystemSchemaVersion") {
    Some(value) => value.parse::<u32>()?,
    _ => return Err(ReadInfoFileError::MissingPluginSystemSchemaVersion),
  };

  let latest_plugins = match obj.take_array("latest") {
    Some(arr) => {
      let mut plugins = Vec::new();
      for value in arr.into_iter() {
        plugins.push(get_latest_plugin(value)?);
      }
      plugins
    }
    _ => return Err(ReadInfoFileError::MissingLatestArray),
  };

  Ok(InfoFile {
    plugin_system_schema_version,
    latest_plugins,
  })
}

fn get_latest_plugin(value: JsonValue) -> Result<InfoFilePluginInfo, ReadInfoFileError> {
  let mut obj = match value {
    JsonValue::Object(obj) => obj,
    _ => return Err(ReadInfoFileError::ExpectedPluginObject),
  };
  let name = get_string(&mut obj, "name")?;
  let display_name = obj.take_string("displayName").map(|name| name.into_owned());
  let version = get_string(&mut obj, "version")?;
  let url = get_string(&mut obj, "url")?;
  let config_key = obj.take_string("configKey").map(|k| k.into_owned());
  let file_extensions = get_string_array(&mut obj, "fileExtensions")?;
  let file_names = get_string_array(&mut obj, "fileNames").unwrap_or_default(); // compatible with old configuration
  let config_excludes = get_string_array(&mut obj, "configExcludes")?;
  let checksum = obj.take_string("checksum").map(|s| s.into_owned());
  // a malformed `npm` property is ignored (keeping the url) rather than
  // failing the whole info file
  let npm = obj.take_object("npm").and_then(PluginNpmInfo::parse);
  // these are only used by `dprint init`, so parse them leniently rather than
  // failing the whole info file when a single entry is malformed
  let additive = obj.take_boolean("additive").unwrap_or(false);
  // truthy so that a value the author clearly meant to set, but set to a
  // non-boolean, keeps the plugin out rather than pre-selecting it against their
  // intent — the plugin is still offered in the picker either way
  let never_preselect = obj.take("neverPreselect").is_some_and(|value| is_truthy(&value));
  let default_config = obj.take_object("defaultConfig").map(|o| jsonc_to_serde(JsonValue::Object(o)));
  let config_items = obj.take_array("configItems").map(parse_config_items).unwrap_or_default();

  Ok(InfoFilePluginInfo {
    name,
    display_name,
    version,
    url,
    config_key,
    file_extensions,
    file_names,
    config_excludes,
    checksum,
    additive,
    never_preselect,
    npm,
    default_config,
    config_items,
  })
}

fn parse_config_items(arr: JsonArray) -> Vec<InfoFileConfigItem> {
  let mut items = Vec::new();
  for value in arr.into_iter() {
    let JsonValue::Object(mut obj) = value else {
      continue;
    };
    let (file_extensions, file_names) = match obj.take_object("match") {
      Some(mut match_obj) => (
        take_string_array(&mut match_obj, "fileExtensions"),
        take_string_array(&mut match_obj, "fileNames"),
      ),
      None => (Vec::new(), Vec::new()),
    };
    let config = obj
      .take_object("config")
      .map(|o| jsonc_to_serde(JsonValue::Object(o)))
      .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
    items.push(InfoFileConfigItem {
      file_extensions,
      file_names,
      config,
    });
  }
  items
}

/// Whether a value is truthy by JavaScript's rules: `false`, `null`, `0` and
/// `""` are falsy and everything else (including `"false"`, `[]` and `{}`) is
/// truthy.
fn is_truthy(value: &JsonValue) -> bool {
  match value {
    JsonValue::Null => false,
    JsonValue::Boolean(value) => *value,
    JsonValue::Number(value) => value.parse::<f64>().map(|value| value != 0.0).unwrap_or(true),
    JsonValue::String(value) => !value.is_empty(),
    JsonValue::Array(_) | JsonValue::Object(_) => true,
  }
}

/// Converts a parsed jsonc value into an owned `serde_json::Value`.
fn jsonc_to_serde(value: JsonValue) -> serde_json::Value {
  use serde_json::Value as Json;
  match value {
    JsonValue::Null => Json::Null,
    JsonValue::Boolean(value) => Json::Bool(value),
    JsonValue::Number(value) => serde_json::from_str(value).unwrap_or(Json::Null),
    JsonValue::String(value) => Json::String(value.into_owned()),
    JsonValue::Array(arr) => Json::Array(arr.into_iter().map(jsonc_to_serde).collect()),
    JsonValue::Object(obj) => Json::Object(obj.into_iter().map(|(key, value)| (key.into_owned(), jsonc_to_serde(value))).collect()),
  }
}

/// Gets a string array, ignoring the key when it's missing or any non-string entries.
fn take_string_array(obj: &mut JsonObject, key: &str) -> Vec<String> {
  match obj.take_array(key) {
    Some(arr) => arr
      .into_iter()
      .filter_map(|value| match value {
        JsonValue::String(value) => Some(value.into_owned()),
        _ => None,
      })
      .collect(),
    None => Vec::new(),
  }
}

fn get_string_array(value: &mut JsonObject, key: &str) -> Result<Vec<String>, ReadInfoFileError> {
  let mut result = Vec::new();
  for item in get_array(value, key)? {
    match item {
      JsonValue::String(item) => result.push(item.into_owned()),
      _ => return Err(ReadInfoFileError::NonStringArrayItem { key: key.to_string() }),
    }
  }
  Ok(result)
}

fn get_string(value: &mut JsonObject, name: &str) -> Result<String, ReadInfoFileError> {
  match value.take_string(name) {
    Some(text) => Ok(text.into_owned()),
    _ => Err(ReadInfoFileError::MissingString { name: name.to_string() }),
  }
}

fn get_array<'a>(value: &mut JsonObject<'a>, name: &str) -> Result<JsonArray<'a>, ReadInfoFileError> {
  match value.take_array(name) {
    Some(arr) => Ok(arr),
    _ => Err(ReadInfoFileError::MissingArray { name: name.to_string() }),
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::environment::TestInfoFileConfigItem;
  use crate::environment::TestInfoFileMatch;
  use crate::environment::TestInfoFilePlugin;
  use pretty_assertions::assert_eq;

  #[test]
  fn should_get_info() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-typescript".to_string(),
            version: "0.17.2".to_string(),
            url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
            config_key: Some("typescript".to_string()),
            file_extensions: vec!["ts".to_string(), "tsx".to_string()],
            config_excludes: vec!["**/node_modules".to_string()],
            ..Default::default()
          })
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-jsonc".to_string(),
            display_name: Some("someone/jsonc".to_string()),
            version: "0.2.3".to_string(),
            url: "https://plugins.dprint.dev/json-0.2.3.wasm".to_string(),
            config_key: None,
            file_extensions: vec!["json".to_string()],
            file_names: Some(vec!["test-file".to_string()]),
            config_excludes: vec!["**/*-lock.json".to_string()],
            checksum: Some("test-checksum".to_string()),
            additive: true,
            never_preselect: true,
            ..Default::default()
          });
      })
      .build();
    environment.clone().run_in_runtime(async move {
      let info_file = read_info_file(&Downloader::for_testing(&environment)).await.unwrap();
      assert_eq!(
        info_file,
        InfoFile {
          plugin_system_schema_version: 4,
          latest_plugins: vec![
            InfoFilePluginInfo {
              name: "dprint-plugin-typescript".to_string(),
              display_name: None,
              version: "0.17.2".to_string(),
              url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
              config_key: Some("typescript".to_string()),
              file_extensions: vec!["ts".to_string(), "tsx".to_string()],
              file_names: vec![],
              config_excludes: vec!["**/node_modules".to_string()],
              checksum: None,
              additive: false,
              never_preselect: false,
              npm: None,
              default_config: None,
              config_items: vec![],
            },
            InfoFilePluginInfo {
              name: "dprint-plugin-jsonc".to_string(),
              display_name: Some("someone/jsonc".to_string()),
              version: "0.2.3".to_string(),
              url: "https://plugins.dprint.dev/json-0.2.3.wasm".to_string(),
              config_key: None,
              file_extensions: vec!["json".to_string()],
              file_names: vec!["test-file".to_string()],
              config_excludes: vec!["**/*-lock.json".to_string()],
              checksum: Some("test-checksum".to_string()),
              additive: true,
              never_preselect: true,
              npm: None,
              default_config: None,
              config_items: vec![],
            }
          ],
        }
      )
    });
  }

  #[test]
  fn should_parse_default_config_and_config_items() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "dprint-plugin-exec".to_string(),
          version: "0.5.0".to_string(),
          url: "https://plugins.dprint.dev/exec-0.5.0.json".to_string(),
          config_key: Some("exec".to_string()),
          file_extensions: vec![],
          config_excludes: vec![],
          checksum: Some("checksum".to_string()),
          default_config: Some(serde_json::json!({ "cwd": "${configDir}" })),
          config_items: vec![TestInfoFileConfigItem {
            file_match: TestInfoFileMatch {
              file_extensions: vec!["rs".to_string()],
              file_names: vec![],
            },
            config: serde_json::json!({ "commands": [{ "command": "rustfmt", "exts": ["rs"] }] }),
          }],
          ..Default::default()
        });
      })
      .build();
    environment.clone().run_in_runtime(async move {
      let info_file = read_info_file(&Downloader::for_testing(&environment)).await.unwrap();
      let plugin = &info_file.latest_plugins[0];
      assert_eq!(plugin.default_config, Some(serde_json::json!({ "cwd": "${configDir}" })));
      assert_eq!(
        plugin.config_items,
        vec![InfoFileConfigItem {
          file_extensions: vec!["rs".to_string()],
          file_names: vec![],
          config: serde_json::json!({ "commands": [{ "command": "rustfmt", "exts": ["rs"] }] }),
        }]
      );
    });
  }

  #[test]
  fn should_parse_npm_info() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      REMOTE_INFO_URL,
      r#"{
  "schemaVersion": 4,
  "pluginSystemSchemaVersion": 4,
  "latest": [{
    "name": "npm-plugin",
    "version": "1.0.0",
    "url": "https://plugins.dprint.dev/wasm-1.0.0.wasm",
    "fileExtensions": ["w"],
    "configExcludes": [],
    "npm": { "name": "@dprint/wasm-plugin" }
  }, {
    "name": "no-npm-name",
    "version": "2.0.0",
    "url": "https://plugins.dprint.dev/other-2.0.0.wasm",
    "fileExtensions": ["o"],
    "configExcludes": [],
    "npm": { "notTheName": "@dprint/other" }
  }, {
    "name": "no-npm",
    "version": "3.0.0",
    "url": "https://plugins.dprint.dev/plain-3.0.0.wasm",
    "fileExtensions": ["p"],
    "configExcludes": []
  }]
}"#
        .as_bytes(),
    );
    environment.clone().run_in_runtime(async move {
      let info_file = read_info_file(&Downloader::for_testing(&environment)).await.unwrap();
      let plugins = info_file.latest_plugins;
      assert_eq!(
        plugins[0].npm,
        Some(PluginNpmInfo {
          name: "@dprint/wasm-plugin".to_string(),
          path: None,
        })
      );
      // an npm property with no package name says nothing
      assert_eq!(plugins[1].npm, None);
      assert_eq!(plugins[2].npm, None);
    });
  }

  #[test]
  fn should_parse_init_fields_leniently() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      REMOTE_INFO_URL,
      r#"{
  "schemaVersion": 4,
  "pluginSystemSchemaVersion": 4,
  "latest": [{
    "name": "p",
    "version": "1.0.0",
    "url": "https://plugins.dprint.dev/p.wasm",
    "fileExtensions": ["x"],
    "configExcludes": [],
    "additive": "not-a-bool",
    "neverPreselect": "not-a-bool",
    "defaultConfig": "not-an-object",
    "configItems": [
      "not-an-object",
      { "config": { "a": 1 } },
      { "match": { "fileExtensions": ["y", 5] }, "config": { "b": 2 } }
    ]
  }]
}"#
        .as_bytes(),
    );
    environment.clone().run_in_runtime(async move {
      let info_file = read_info_file(&Downloader::for_testing(&environment)).await.unwrap();
      let plugin = &info_file.latest_plugins[0];
      // a non-boolean additive is ignored rather than failing the whole info file
      assert!(!plugin.additive);
      // a non-boolean neverPreselect is truthy, so it keeps the plugin out
      assert!(plugin.never_preselect);
      // a non-object defaultConfig is ignored rather than failing the whole info file
      assert_eq!(plugin.default_config, None);
      assert_eq!(
        plugin.config_items,
        vec![
          // the bare string entry is skipped; a missing `match` defaults to no matchers
          InfoFileConfigItem {
            file_extensions: vec![],
            file_names: vec![],
            config: serde_json::json!({ "a": 1 }),
          },
          // the non-string extension is dropped
          InfoFileConfigItem {
            file_extensions: vec!["y".to_string()],
            file_names: vec![],
            config: serde_json::json!({ "b": 2 }),
          },
        ]
      );
    });
  }

  #[test]
  fn should_parse_never_preselect_as_truthy() {
    let cases = [
      ("false", false),
      ("null", false),
      ("0", false),
      ("0.0", false),
      ("\"\"", false),
      ("true", true),
      ("1", true),
      ("\"false\"", true),
      ("[]", true),
      ("{}", true),
    ];
    for (text, expected) in cases {
      let value = parse_to_value(text, &Default::default()).unwrap().unwrap();
      assert_eq!(is_truthy(&value), expected, "{text}");
    }
  }

  #[test]
  fn should_error_if_schema_version_is_different() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      REMOTE_INFO_URL,
      r#"{
    "schemaVersion": 1,
}"#
        .as_bytes(),
    );
    environment.clone().run_in_runtime(async move {
      let message = read_info_file(&Downloader::for_testing(&environment)).await.err().unwrap();
      assert_eq!(
        message.to_string(),
        "Cannot handle schema version 1. Expected 4. This might mean your dprint CLI version is old and isn't able to get the latest information."
      );
    });
  }

  #[test]
  fn should_error_if_no_plugin_system_set() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      REMOTE_INFO_URL,
      r#"{
    "schemaVersion": 4,
}"#
        .as_bytes(),
    );
    environment.clone().run_in_runtime(async move {
      let message = read_info_file(&Downloader::for_testing(&environment)).await.err().unwrap();
      assert_eq!(message.to_string(), "Could not find plugin system schema version.");
    });
  }

  #[test]
  fn should_error_when_info_file_not_exists() {
    let environment = TestEnvironment::new();
    environment.clone().run_in_runtime(async move {
      let message = read_info_file(&Downloader::for_testing(&environment)).await.err().unwrap();
      assert_eq!(message.to_string(), "Error downloading https://plugins.dprint.dev/info.json - 404 Not Found");
    });
  }

  #[test]
  fn should_error_when_info_file_errors() {
    let environment = TestEnvironment::new();
    environment.add_remote_file_error("https://plugins.dprint.dev/info.json", "Some Error");
    environment.clone().run_in_runtime(async move {
      let message = read_info_file(&Downloader::for_testing(&environment)).await.err().unwrap();
      assert_eq!(message.to_string(), "Some Error");
    });
  }
}
