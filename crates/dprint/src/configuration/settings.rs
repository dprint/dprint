use std::path::PathBuf;

use jsonc_parser::cst::CstRootNode;
use serde::Deserialize;

use crate::environment::Environment;
use crate::utils::HostPattern;

use super::get_init_config_file_text::to_cst_input;
use super::resolve_global_config_dir_path;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
  #[error("Could not find the global config directory.")]
  MissingGlobalConfigDir,
  #[error("Failed reading {}", path.display())]
  Read {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
  #[error("Failed parsing {}", path.display())]
  Parse {
    path: PathBuf,
    #[source]
    err: jsonc_parser::errors::ParseError,
  },
  #[error("Failed parsing {}: expected an object.", path.display())]
  ExpectedObject { path: PathBuf },
  #[error("Failed parsing \"editor\" in {}: expected an object.", path.display())]
  ExpectedEditorObject { path: PathBuf },
  #[error("Failed parsing \"editor\" in {}", path.display())]
  ParseEditor {
    path: PathBuf,
    #[source]
    err: serde_json::Error,
  },
  #[error("Failed writing {}", path.display())]
  Write {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
}

/// Name of the file in the global config directory, next to the global config
/// file, that has the user's settings that aren't formatting configuration.
const SETTINGS_FILE_NAME: &str = "settings.json";

/// The user's settings that aren't formatting configuration.
///
/// IMPORTANT: This is only read from the global config directory and never from
/// something a project controls (ex. a config file or the editor's workspace
/// settings) because that would let a project allow itself to run process
/// plugins.
///
/// Every version of dprint that's installed reads the same file (ex. a
/// project's npm dprint next to a global one), so it changes by these rules:
///
/// - IMPORTANT: It's `settings.json` in the global config directory, which
///   every version finds the same way (see `resolve_global_config_dir_path`).
///
/// - The editors don't use the settings when the file can't be read or
///   `editor` doesn't parse (ex. a value has another type). They fail closed
///   to the narrowest state instead, and say why in the messages that ask the
///   user: they automatically download from no domains, not even the default ones, so every download
///   needs to be approved, and they ask before running process plugins, where
///   they apply the stored denials but not the stored allows (like with an
///   approvals file from a newer version, see `EditorApprovals`).
/// - A property that a version doesn't know is only logged with a warning to
///   update dprint (see `Settings::get_editor_warning`), and so is an
///   `editor.autoDownloadDomains` entry that isn't a domain, which is left out. The
///   rest of the settings are used, so an older version doesn't honor a
///   setting a newer version adds, including one that narrows what's allowed.
/// - A property outside of `editor` may change its shape (ex. the type of a
///   value in `init`), because only `editor` is parsed strictly. A version
///   that can't parse another property only ignores it and doesn't write
///   over it (ex. `dprint init` warns, uses its defaults, and doesn't save
///   the preferences). A version that can parse it keeps what it doesn't know
///   in it when it writes it (ex. `dprint init` keeps a property of `init`
///   or of a preferred plugin that a newer version added).
#[derive(Debug, Default)]
pub struct Settings {
  /// The settings of the editor integrations (the language server and the
  /// editor service).
  pub editor: EditorSettings,
  /// What the user told `dprint init` to remember for the next time it runs,
  /// which is parsed when it's used (see `read_init_preferences`) so that a
  /// value this version can't parse doesn't keep the editors from using
  /// `editor`.
  pub init: Option<serde_json::Value>,
  /// The paths of the properties dprint doesn't know (ex. `editor.allowProcessPlugin`),
  /// which are likely a typo.
  pub unknown_properties: Vec<String>,
}

impl Settings {
  /// Gets what in `editor` this version of dprint doesn't know (a property,
  /// or a value that isn't a domain), which is only warned about because it
  /// may be a setting of a newer version. It's said after the path of the
  /// file (ex. "has a property ...").
  pub fn get_editor_warning(&self) -> Option<String> {
    if let Some(name) = self.unknown_properties.iter().find(|name| name.starts_with("editor.")) {
      return Some(format!("has a property in \"editor\" that this version of dprint doesn't know ({})", name));
    }
    if let Some((name, domain)) = self.editor.auto_download_domains().find(|(_, domain)| HostPattern::parse(domain).is_none()) {
      return Some(format!("has a value in \"editor.{}\" that isn't a domain (\"{}\")", name, domain));
    }
    None
  }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorSettings {
  /// Whether process plugins run without the user approving them.
  #[serde(default)]
  pub allow_process_plugins: Option<bool>,
  /// The domains the editors download from without asking the user in
  /// addition to the default ones (ex. a private npm registry), which are each
  /// a host, or a domain with a leading `*.` for its subdomains (see
  /// `HostPattern::parse`).
  #[serde(default)]
  auto_download_domains: Vec<String>,
  /// The name of `autoDownloadDomains` in 0.65. It's a property of its own rather
  /// than a serde alias because a file that's also used by that version may have
  /// both of them, which would fail as a duplicate.
  #[serde(default)]
  trusted_domains: Vec<String>,
}

impl EditorSettings {
  /// Gets the domains the editors download from without asking the user in
  /// addition to the default ones with the name of the property each is in.
  pub fn auto_download_domains(&self) -> impl Iterator<Item = (&'static str, &str)> {
    let domains = self.auto_download_domains.iter().map(|domain| ("autoDownloadDomains", domain.as_str()));
    let trusted_domains = self.trusted_domains.iter().map(|domain| ("trustedDomains", domain.as_str()));
    domains.chain(trusted_domains)
  }
}

pub fn get_settings_file_path(environment: &impl Environment) -> Option<PathBuf> {
  resolve_global_config_dir_path(environment).map(|dir| dir.join(SETTINGS_FILE_NAME))
}

/// Reads the settings, which are `None` when there's no settings file. It
/// fails when the file can't be read, isn't an object, or `editor` doesn't
/// parse (ex. it's `null` or a value has another type), and a property
/// outside of `editor` is only parsed when it's used (see `Settings`).
pub fn read_settings(environment: &impl Environment) -> Result<Option<Settings>, SettingsError> {
  // nothing is created just to find out there's nothing in it
  let Some(file_path) = get_settings_file_path(environment) else {
    return Ok(None);
  };
  if !environment.path_exists(&file_path) {
    return Ok(None);
  }
  let text = environment
    .read_file(&file_path)
    .map_err(|err| SettingsError::Read { path: file_path.clone(), err })?;
  let Some(value) = jsonc_parser::parse_to_serde_value::<Option<serde_json::Value>>(&text, &Default::default())
    .map_err(|err| SettingsError::Parse { path: file_path.clone(), err })?
  else {
    return Ok(None);
  };
  let unknown_properties = get_unknown_properties(&value);
  let serde_json::Value::Object(mut obj) = value else {
    return Err(SettingsError::ExpectedObject { path: file_path });
  };
  // IMPORTANT: Only `editor` is parsed strictly, so a property outside of it that
  // changed its shape in another version of dprint doesn't keep the editors from
  // using it, while a value in it that this version can't parse is never ignored.
  let editor = match obj.remove("editor") {
    // serde would parse an array as the values of the properties in order
    Some(editor) if !editor.is_object() => return Err(SettingsError::ExpectedEditorObject { path: file_path }),
    Some(editor) => serde_json::from_value::<EditorSettings>(editor).map_err(|err| SettingsError::ParseEditor { path: file_path, err })?,
    None => Default::default(),
  };
  Ok(Some(Settings {
    editor,
    init: obj.remove("init"),
    unknown_properties,
  }))
}

/// Sets a property of the settings at the path of property names, keeping the
/// rest of the file as it is (ex. its comments) because people edit it too.
/// Provides the path of the file.
pub(super) fn set_setting(environment: &impl Environment, property_path: &[&str], value: serde_json::Value) -> Result<PathBuf, SettingsError> {
  // it's written where every version reads it (see `Settings`)
  let file_path = get_settings_file_path(environment).ok_or(SettingsError::MissingGlobalConfigDir)?;
  if let Some(dir) = file_path.parent() {
    _ = environment.mk_dir_all(dir);
  }
  let text = if environment.path_exists(&file_path) {
    environment
      .read_file(&file_path)
      .map_err(|err| SettingsError::Read { path: file_path.clone(), err })?
  } else {
    String::new()
  };
  let root = CstRootNode::parse(&text, &Default::default()).map_err(|err| SettingsError::Parse { path: file_path.clone(), err })?;
  let (name, parent_names) = property_path.split_last().expect("property path should not be empty");
  let mut obj = root.object_value_or_set();
  for parent_name in parent_names {
    obj = obj.object_value_or_set(parent_name);
  }
  let value = to_cst_input(value);
  match obj.get(name) {
    Some(prop) => prop.set_value(value),
    None => {
      obj.append(name, value);
    }
  }
  let mut text = root.to_string();
  if !text.ends_with('\n') {
    text.push('\n');
  }
  // every version reads it, so it's replaced at once rather than being seen partly written (ex. by a server of
  // another version, which would fail closed) or left that way, and a symlink to it (ex. in a dotfiles repository) is
  // kept
  environment
    .atomic_write_file_bytes_through_symlinks(&file_path, text.as_bytes())
    .map_err(|err| SettingsError::Write { path: file_path.clone(), err })?;
  Ok(file_path)
}

/// The `init` preferences aren't checked because only `dprint init` writes them.
fn get_unknown_properties(value: &serde_json::Value) -> Vec<String> {
  let mut unknown_properties = Vec::new();
  let Some(obj) = value.as_object() else {
    return unknown_properties;
  };
  for (name, value) in obj {
    match name.as_str() {
      "$schema" | "init" => {}
      "editor" => {
        if let Some(editor) = value.as_object() {
          for name in editor.keys() {
            if !matches!(name.as_str(), "allowProcessPlugins" | "autoDownloadDomains" | "trustedDomains") {
              unknown_properties.push(format!("editor.{}", name));
            }
          }
        }
      }
      _ => unknown_properties.push(name.clone()),
    }
  }
  unknown_properties
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironment;
  use pretty_assertions::assert_eq;

  fn ensure_global_config_dir(environment: &TestEnvironment) {
    // macOS only uses this directory when it's already there
    environment.mk_dir_all(get_settings_file_path(environment).unwrap().parent().unwrap()).unwrap();
  }

  #[test]
  fn should_set_a_setting_where_the_settings_are_read() {
    let environment = TestEnvironment::new();
    // a directory that doesn't exist yet is where they're read from too
    environment.set_env_var("DPRINT_CONFIG_DIR", Some("/custom/dprint"));
    let file_path = set_setting(&environment, &["editor", "allowProcessPlugins"], serde_json::json!(false)).unwrap();
    assert_eq!(file_path, get_settings_file_path(&environment).unwrap());
    assert_eq!(read_settings(&environment).unwrap().unwrap().editor.allow_process_plugins, Some(false));
  }

  #[test]
  fn should_set_a_setting_through_a_symlink_to_the_settings_file() {
    let environment = TestEnvironment::new();
    ensure_global_config_dir(&environment);
    let file_path = get_settings_file_path(&environment).unwrap();
    // ex. a symlink to a dotfiles repository, which the test environment has by the canonical path
    environment.mk_dir_all("/dotfiles").unwrap();
    environment.add_canonical_path(&file_path, "/dotfiles/settings.json");
    assert_eq!(
      set_setting(&environment, &["editor", "allowProcessPlugins"], serde_json::json!(false)).unwrap(),
      file_path
    );
    // the file it points to is written rather than a file at the symlink's path, which a real symlink is tested
    // with in `RealEnvironment`
    assert_eq!(
      environment.read_file("/dotfiles/settings.json").unwrap(),
      "{
  \"editor\": {
    \"allowProcessPlugins\": false
  }
}
"
    );
    assert!(!environment.path_exists(&file_path));
  }

  #[test]
  fn should_set_settings_keeping_the_rest_of_the_file() {
    let environment = TestEnvironment::new();
    ensure_global_config_dir(&environment);
    let file_path = get_settings_file_path(&environment).unwrap();
    environment
      .write_file(
        &file_path,
        r#"{
  "editor": {
    // ask before running process plugins
    "allowProcessPlugins": false
  },
  "other": 1
}
"#,
      )
      .unwrap();

    set_setting(&environment, &["editor", "value"], serde_json::json!([1, 2])).unwrap();
    assert_eq!(set_setting(&environment, &["init"], serde_json::json!({ "a": true })).unwrap(), file_path);
    assert_eq!(
      environment.read_file(&file_path).unwrap(),
      r#"{
  "editor": {
    // ask before running process plugins
    "allowProcessPlugins": false,
    "value": [1, 2]
  },
  "other": 1,
  "init": {
    "a": true
  }
}
"#
    );
    assert_eq!(read_settings(&environment).unwrap().unwrap().editor.allow_process_plugins, Some(false));
  }

  #[test]
  fn should_create_settings_file() {
    let environment = TestEnvironment::new();
    ensure_global_config_dir(&environment);
    let file_path = set_setting(&environment, &["editor", "allowProcessPlugins"], serde_json::json!(false)).unwrap();
    assert_eq!(
      environment.read_file(&file_path).unwrap(),
      r#"{
  "editor": {
    "allowProcessPlugins": false
  }
}
"#
    );
  }

  #[test]
  fn should_only_parse_editor_strictly() {
    let environment = TestEnvironment::new();
    ensure_global_config_dir(&environment);
    let file_path = get_settings_file_path(&environment).unwrap();
    // ex. a newer version of dprint changed the shape of the init preferences
    environment
      .write_file(
        &file_path,
        r#"{ "editor": { "allowProcessPlugins": true, "autoDownloadDomains": ["example.com"] }, "init": { "preferredPlugins": ["a"] }, "other": [1] }"#,
      )
      .unwrap();
    let settings = read_settings(&environment).unwrap().unwrap();
    assert_eq!(settings.editor.allow_process_plugins, Some(true));
    assert_eq!(
      settings.editor.auto_download_domains().collect::<Vec<_>>(),
      vec![("autoDownloadDomains", "example.com")]
    );
    assert_eq!(settings.init, Some(serde_json::json!({ "preferredPlugins": ["a"] })));
    assert_eq!(settings.unknown_properties, vec!["other".to_string()]);
    assert_eq!(settings.get_editor_warning(), None);

    // a value in editor that doesn't parse fails
    for text in [
      r#"{ "editor": { "allowProcessPlugins": "yes" } }"#,
      r#"{ "editor": null }"#,
      r#"{ "editor": [] }"#,
      r#"[]"#,
    ] {
      environment.write_file(&file_path, text).unwrap();
      assert!(read_settings(&environment).is_err(), "{}", text);
    }
  }

  #[test]
  fn should_warn_about_a_value_of_either_name_of_auto_download_domains() {
    let environment = TestEnvironment::new();
    ensure_global_config_dir(&environment);
    let file_path = get_settings_file_path(&environment).unwrap();
    for (properties, expected) in [
      (r#""autoDownloadDomains": ["a.com", "*.a.com"], "trustedDomains": ["b.com", "*.b.com"]"#, None),
      (r#""autoDownloadDomains": ["a.com", "*"]"#, Some(("autoDownloadDomains", "*"))),
      (r#""trustedDomains": ["!a.com"]"#, Some(("trustedDomains", "!a.com"))),
      (
        r#""autoDownloadDomains": ["a.com"], "trustedDomains": [".b.com"]"#,
        Some(("trustedDomains", ".b.com")),
      ),
    ] {
      environment.write_file(&file_path, &format!("{{ \"editor\": {{ {} }} }}", properties)).unwrap();
      let settings = read_settings(&environment).unwrap().unwrap();
      assert_eq!(settings.unknown_properties, Vec::<String>::new());
      assert_eq!(
        settings.get_editor_warning(),
        expected.map(|(name, value)| format!("has a value in \"editor.{}\" that isn't a domain (\"{}\")", name, value)),
        "{}",
        properties
      );
    }
  }

  #[test]
  fn should_not_replace_settings_that_do_not_parse() {
    let environment = TestEnvironment::new();
    ensure_global_config_dir(&environment);
    let file_path = get_settings_file_path(&environment).unwrap();
    environment.write_file(&file_path, "{ nope").unwrap();
    assert!(read_settings(&environment).is_err());
    assert!(set_setting(&environment, &["init"], serde_json::json!({})).is_err());
    assert_eq!(environment.read_file(&file_path).unwrap(), "{ nope");
  }
}
