use std::cell::RefCell;
use std::collections::HashSet;

use jsonc_parser::JsonValue;
use jsonc_parser::parse_to_value;
use url::Url;

use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::plugins::PluginNpmInfo;
use crate::plugins::PluginSourceReference;
use crate::plugins::ResolveNpmLatestOptions;
use crate::plugins::ResolveNpmPluginError;
use crate::plugins::ResolvedNpmPlugin;
use crate::utils::DownloadError;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::replace_control_chars;

const SCHEMA_VERSION: u8 = 1;

#[derive(Debug, thiserror::Error)]
pub enum ReadUpdateUrlError {
  #[error(transparent)]
  Download(#[from] DownloadError),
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
    "Cannot handle schema version {actual}. Expected {expected}. This might mean your dprint CLI \
    version is old and isn't able to get the latest information or the registry \
    needs to update its schema version."
  )]
  UnsupportedSchemaVersion { actual: u32, expected: u8 },
  #[error("Expected to find a version property in the data.")]
  MissingVersion,
  #[error("Expected to find a url property in the data.")]
  MissingUrl,
}

impl ReadUpdateUrlError {
  pub fn is_host_not_allowed(&self) -> bool {
    match self {
      Self::Download(err) => err.is_host_not_allowed(),
      Self::Utf8(_)
      | Self::JsonParse(_)
      | Self::ParseInt(_)
      | Self::ExpectedRootObject
      | Self::MissingSchemaVersion
      | Self::UnsupportedSchemaVersion { .. }
      | Self::MissingVersion
      | Self::MissingUrl => false,
    }
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginUpdateUrlInfo {
  pub url: String,
  pub version: String,
  pub checksum: Option<String>,
  /// The npm package the plugin is published to. When present, the CLI writes
  /// an npm specifier into config files instead of the plugin's url.
  pub npm: Option<PluginNpmInfo>,
  /// The message the plugin was deprecated with (ex. that it was replaced by
  /// another plugin), or `None` if it isn't deprecated.
  pub deprecated: Option<String>,
}

impl PluginUpdateUrlInfo {
  /// Resolves this plugin's npm package from the registry, when it's
  /// distributed on npm. `None` means it isn't, so its url is what belongs in
  /// a config file.
  pub async fn resolve_npm(
    &self,
    downloader: &Downloader<impl Environment>,
    options: ResolveNpmLatestOptions,
  ) -> Option<Result<ResolvedNpmPlugin, ResolveNpmPluginError>> {
    Some(self.npm.as_ref()?.resolve_latest(downloader, self.plugin_kind(), options).await)
  }

  /// The plugin's url as a source reference.
  pub fn as_source_reference(&self) -> Result<PluginSourceReference, url::ParseError> {
    Ok(PluginSourceReference {
      path_source: PathSource::new_remote(Url::parse(&self.url)?),
      checksum: self.checksum.clone(),
    })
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

  /// Warns when the plugin is deprecated, using the message its publisher
  /// left. Warns once per plugin since several config files can use the same
  /// plugin.
  pub fn warn_if_deprecated(&self, plugin_name: &str, environment: &impl Environment) {
    let Some(message) = &self.deprecated else {
      return;
    };
    if WARNED_DEPRECATED_PLUGINS.with_borrow_mut(|warned| warned.insert(self.url.clone())) {
      // the message is whatever the publisher wrote, so don't let it send
      // escape sequences to the terminal
      log_warn!(environment, "Plugin {} is deprecated: {}", plugin_name, replace_control_chars(message));
    }
  }
}

thread_local! {
  static WARNED_DEPRECATED_PLUGINS: RefCell<HashSet<String>> = Default::default();
}

pub async fn read_update_url(downloader: &impl FileDownloader, url: &Url) -> Result<Option<PluginUpdateUrlInfo>, ReadUpdateUrlError> {
  let info_bytes = match downloader.download_file(url, DownloadOptions::default()).await?.1 {
    Some(result) => result.content,
    None => return Ok(None),
  };
  let info_text = String::from_utf8(info_bytes.to_vec())?;
  let json_value = parse_to_value(&info_text, &Default::default())?;
  let mut obj = match json_value {
    Some(JsonValue::Object(obj)) => obj,
    _ => return Err(ReadUpdateUrlError::ExpectedRootObject),
  };

  // check schema version
  let schema_version = match obj.take_number("schemaVersion") {
    Some(value) => value.parse::<u32>()?,
    _ => return Err(ReadUpdateUrlError::MissingSchemaVersion),
  };
  if schema_version != SCHEMA_VERSION as u32 {
    return Err(ReadUpdateUrlError::UnsupportedSchemaVersion {
      actual: schema_version,
      expected: SCHEMA_VERSION,
    });
  }

  let version = obj.take_string("version").ok_or(ReadUpdateUrlError::MissingVersion)?;
  let url = obj.take_string("url").ok_or(ReadUpdateUrlError::MissingUrl)?;
  let checksum = obj.take_string("checksum");
  // a malformed `npm` property is ignored (keeping the url) rather than
  // failing the update lookup
  let npm = obj.take_object("npm").and_then(PluginNpmInfo::parse);
  // like npm, an empty message means the plugin isn't deprecated
  let deprecated = obj.take_string("deprecated").filter(|message| !message.is_empty());

  Ok(Some(PluginUpdateUrlInfo {
    version: version.to_string(),
    url: url.to_string(),
    checksum: checksum.map(|c| c.to_string()),
    npm,
    deprecated: deprecated.map(|message| message.to_string()),
  }))
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironmentBuilder;
  use crate::utils::Downloader;

  #[test]
  fn should_get_valid() {
    let mut builder = TestEnvironmentBuilder::new();
    builder
      .add_remote_file(
        "https://plugins.dprint.dev/plugin/latest.json",
        r#"{ "schemaVersion": 1, "url": "url", "version": "version" }"#,
      )
      .add_remote_file(
        "https://plugins.dprint.dev/plugin/latest-checksum.json",
        r#"{ "schemaVersion": 1, "url": "url2", "version": "version2", "checksum": "checksum" }"#,
      );
    let environment = builder.build();
    environment.clone().run_in_runtime(async move {
      assert_eq!(
        read_update_url(
          &Downloader::for_testing(&environment),
          &Url::parse("https://plugins.dprint.dev/plugin/latest.json").unwrap()
        )
        .await
        .unwrap(),
        Some(PluginUpdateUrlInfo {
          version: "version".to_string(),
          url: "url".to_string(),
          checksum: None,
          npm: None,
          deprecated: None,
        })
      );
      assert_eq!(
        read_update_url(
          &Downloader::for_testing(&environment),
          &Url::parse("https://plugins.dprint.dev/plugin/latest-checksum.json").unwrap()
        )
        .await
        .unwrap(),
        Some(PluginUpdateUrlInfo {
          version: "version2".to_string(),
          url: "url2".to_string(),
          checksum: Some("checksum".to_string()),
          npm: None,
          deprecated: None,
        })
      );
    })
  }

  #[test]
  fn should_get_deprecation_message() {
    let mut builder = TestEnvironmentBuilder::new();
    builder
      .add_remote_file(
        "https://plugins.dprint.dev/plugin/latest.json",
        r#"{ "schemaVersion": 1, "url": "url", "version": "version", "deprecated": "Use other-plugin instead." }"#,
      )
      .add_remote_file(
        "https://plugins.dprint.dev/plugin/latest-undeprecated.json",
        r#"{ "schemaVersion": 1, "url": "url", "version": "version", "deprecated": "" }"#,
      );
    let environment = builder.build();
    environment.clone().run_in_runtime(async move {
      let read = |url: &'static str| {
        let environment = environment.clone();
        async move {
          read_update_url(&Downloader::for_testing(&environment), &Url::parse(url).unwrap())
            .await
            .unwrap()
            .unwrap()
        }
      };
      assert_eq!(
        read("https://plugins.dprint.dev/plugin/latest.json").await.deprecated,
        Some("Use other-plugin instead.".to_string())
      );
      // like npm, an empty message means it isn't deprecated
      assert_eq!(read("https://plugins.dprint.dev/plugin/latest-undeprecated.json").await.deprecated, None);
    })
  }

  #[test]
  fn should_resolve_npm_package_from_the_registry() {
    // the version comes from npm, not from the (possibly stale) latest.json
    let mut builder = TestEnvironmentBuilder::new();
    builder
      .add_remote_file(
        "https://plugins.dprint.dev/plugin/latest.json",
        r#"{
  "schemaVersion": 1,
  "url": "https://plugins.dprint.dev/json-1.0.0.wasm",
  "version": "1.0.0",
  "npm": { "name": "@dprint/json" }
}"#,
      )
      .add_remote_file_bytes(
        "https://registry.npmjs.org/@dprint/json",
        serde_json::json!({ "dist-tags": { "latest": "1.1.0" }, "versions": { "1.1.0": {} } })
          .to_string()
          .into_bytes(),
      );
    let environment = builder.build();
    environment.clone().run_in_runtime(async move {
      let plugin = read_update_url(
        &Downloader::for_testing(&environment),
        &Url::parse("https://plugins.dprint.dev/plugin/latest.json").unwrap(),
      )
      .await
      .unwrap()
      .unwrap();
      assert_eq!(
        plugin.npm,
        Some(PluginNpmInfo {
          name: "@dprint/json".to_string(),
          path: None,
        })
      );

      let resolved = plugin
        .resolve_npm(
          &Downloader::for_testing(&environment),
          ResolveNpmLatestOptions {
            minimum_dependency_age: None,
            force_checksum: false,
            base_dir: None,
          },
        )
        .await
        .unwrap()
        .unwrap();
      assert_eq!(resolved.version, "1.1.0");
      assert_eq!(resolved.config_file_entry(), "npm:@dprint/json@1.1.0");
    })
  }

  #[test]
  fn should_err_invalid() {
    let mut builder = TestEnvironmentBuilder::new();
    builder.add_remote_file(
      "https://plugins.dprint.dev/plugin/latest.json",
      r#"{ "schemaVersion": 205, "url": "url", "version": "version" }"#,
    );
    let environment = builder.build();
    environment.clone().run_in_runtime(async move {
      assert_eq!(
        read_update_url(
          &Downloader::for_testing(&environment),
          &Url::parse("https://plugins.dprint.dev/plugin/latest.json").unwrap()
        )
        .await
        .err()
        .unwrap()
        .to_string(),
        concat!(
          "Cannot handle schema version 205. Expected 1. This might mean your dprint CLI version ",
          "is old and isn't able to get the latest information or the registry needs to update its schema version.",
        )
      );
      assert_eq!(
        read_update_url(
          &Downloader::for_testing(&environment),
          &Url::parse("https://plugins.dprint.dev/plugin/not-exists.json").unwrap()
        )
        .await
        .unwrap(),
        None,
      );
    });
  }
}
