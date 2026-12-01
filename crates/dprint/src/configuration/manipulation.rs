use dprint_core::configuration::ConfigKeyValue;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::ConfigChangeKind;
use dprint_core::plugins::ConfigChangePathItem;
use dprint_core::plugins::error_to_string;
use jsonc_parser::cst::CstContainerNode;
use jsonc_parser::cst::CstInputValue;
use jsonc_parser::cst::CstLeafNode;
use jsonc_parser::cst::CstNode;
use jsonc_parser::cst::CstObject;
use jsonc_parser::cst::CstRootNode;
use jsonc_parser::json;

use super::get_init_config_file_text::to_cst_input;
use crate::plugins::PluginSourceReference;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::parse_npm_specifier;

#[derive(Debug, thiserror::Error)]
#[error("Failed parsing config file")]
pub struct ParseConfigFileError(#[from] pub jsonc_parser::errors::ParseError);

#[derive(Debug)]
pub struct PluginUpdateInfo {
  pub name: String,
  pub old_version: String,
  pub old_reference: PluginSourceReference,
  pub new_version: String,
  pub new_reference: PluginSourceReference,
}

impl PluginUpdateInfo {
  /// Whether this would actually change the config file.
  ///
  /// A plugin already at the latest version still changes when it moves to an
  /// npm package, which is the only source move the update performs — a
  /// difference in urls at the same version is left alone (the entry may not
  /// even live in this file, ex. when it comes from an `extends`ed config), as
  /// is a checksum that differs without a version change.
  pub fn is_change(&self) -> bool {
    self.old_version != self.new_version || self.is_move_to_npm()
  }

  /// Whether this moves the entry from a url (or a local path) to the plugin's
  /// npm package, rather than only bumping its version.
  pub fn is_move_to_npm(&self) -> bool {
    matches!(self.new_reference.path_source, PathSource::Npm(_)) && !matches!(self.old_reference.path_source, PathSource::Npm(_))
  }

  pub fn is_wasm(&self) -> bool {
    self.new_reference.plugin_kind() == Some(PluginKind::Wasm)
  }

  pub fn get_full_new_config_url(&self) -> String {
    // only add the checksum if not wasm or previously had a checksum
    let should_add_checksum = !self.is_wasm() || self.old_reference.checksum.is_some();
    if should_add_checksum {
      self.new_reference.to_full_string()
    } else {
      self.new_reference.without_checksum().to_string()
    }
  }
}

pub fn update_plugin_in_config(file_text: &str, info: &PluginUpdateInfo) -> String {
  let new_url = info.get_full_new_config_url();
  // npm references normalize their display form (the default `/plugin.wasm`
  // path is stripped), so `info.old_reference.to_string()` is often a strict
  // prefix of the original config text. A naive `replace` would leave the
  // `/plugin.wasm[@checksum]` suffix glued to the new version. For npm we
  // always go through the CST path so we never fall back to the buggy
  // prefix-replace; if the entry isn't in this file (e.g. it lives in an
  // `extends`ed config) we return the file unchanged.
  if let PathSource::Npm(_) = &info.old_reference.path_source {
    return replace_npm_plugin_in_config(file_text, &info.old_reference, &new_url);
  }
  file_text.replace(&info.old_reference.to_string(), &new_url)
}

fn replace_npm_plugin_in_config(file_text: &str, old_reference: &PluginSourceReference, new_url: &str) -> String {
  let PathSource::Npm(npm_source) = &old_reference.path_source else {
    return file_text.to_string();
  };
  let Ok(root) = CstRootNode::parse(file_text, &Default::default()) else {
    // unparseable config — don't risk corrupting it via prefix-replace
    return file_text.to_string();
  };
  let Some(plugins) = root.object_value().and_then(|obj| obj.array_value("plugins")) else {
    // no plugins array in this file (e.g. plugins come from an extends);
    // nothing to rewrite here
    return file_text.to_string();
  };
  // collect every matching string lit first, then replace each. The
  // PluginUpdateInfo passed in identifies a single logical entry, but the
  // same string can appear more than once in the array (e.g. via copy/paste);
  // leaving a stale duplicate around would just make the next config update
  // flag it again.
  let mut matches = Vec::new();
  for element in plugins.elements() {
    let CstNode::Leaf(CstLeafNode::StringLit(string_lit)) = element else {
      continue;
    };
    // a string with an invalid JSON escape isn't ours to interpret; skip it
    // and keep scanning the rest of the array.
    let Ok(entry_text) = string_lit.decoded_value() else {
      continue;
    };
    let Ok(parsed) = parse_npm_specifier(&entry_text) else {
      continue;
    };
    if parsed.specifier == npm_source.specifier && parsed.checksum == old_reference.checksum {
      matches.push(string_lit);
    }
  }
  if matches.is_empty() {
    return file_text.to_string();
  }
  for string_lit in matches {
    string_lit.replace_with(json!(new_url));
  }
  root.to_string()
}

/// Gets the entries of a configuration file's `extends` property, which may be
/// a string or an array of strings.
pub fn get_extends_in_config(file_text: &str) -> Result<Vec<String>, ParseConfigFileError> {
  let root = CstRootNode::parse(file_text, &Default::default())?;
  Ok(
    get_extends_string_lits(&root)
      .into_iter()
      .filter_map(|string_lit| string_lit.decoded_value().ok())
      .collect(),
  )
}

/// Replaces every entry in a configuration file's `extends` property that's
/// `old_specifier` with `new_specifier`, returning the file unchanged when
/// there's no such entry.
pub fn replace_extends_in_config(file_text: &str, old_specifier: &str, new_specifier: &str) -> String {
  let Ok(root) = CstRootNode::parse(file_text, &Default::default()) else {
    return file_text.to_string();
  };
  let matches = get_extends_string_lits(&root)
    .into_iter()
    .filter(|string_lit| string_lit.decoded_value().ok().as_deref() == Some(old_specifier))
    .collect::<Vec<_>>();
  if matches.is_empty() {
    return file_text.to_string();
  }
  for string_lit in matches {
    string_lit.replace_with(json!(new_specifier));
  }
  root.to_string()
}

fn get_extends_string_lits(root: &CstRootNode) -> Vec<jsonc_parser::cst::CstStringLit> {
  let Some(value) = root.object_value().and_then(|obj| obj.get("extends")).and_then(|prop| prop.value()) else {
    return Vec::new();
  };
  if let Some(string_lit) = value.as_string_lit() {
    return vec![string_lit];
  }
  match value.as_array() {
    Some(array) => array.elements().into_iter().filter_map(|element| element.as_string_lit()).collect(),
    None => Vec::new(),
  }
}

/// Adds `urls_to_add` to the config's `plugins` array, first dropping every
/// existing npm entry whose package name appears in `npm_packages_to_replace`
/// (regardless of version, path, or checksum) so re-adding a package replaces
/// it rather than appending a duplicate. The whole operation runs on a single
/// CST parse, so the file is parsed and serialized only once no matter how
/// many entries are removed or added.
///
/// A package in `npm_packages_to_replace` with no matching entry (e.g. it
/// lives in an `extends`ed config) is simply a no-op for the removal step.
pub fn add_plugins_to_config(file_text: &str, npm_packages_to_replace: &[String], urls_to_add: &[String]) -> Result<String, ParseConfigFileError> {
  let root_node = CstRootNode::parse(file_text, &Default::default())?;

  // drop pre-existing npm entries for the packages being (re-)added
  if !npm_packages_to_replace.is_empty()
    && let Some(plugins) = root_node.object_value().and_then(|obj| obj.array_value("plugins"))
  {
    for element in plugins.elements() {
      let CstNode::Leaf(CstLeafNode::StringLit(string_lit)) = &element else {
        continue;
      };
      // a string with an invalid JSON escape isn't ours to interpret; skip it
      let Ok(entry_text) = string_lit.decoded_value() else {
        continue;
      };
      let Ok(parsed) = parse_npm_specifier(&entry_text) else {
        continue;
      };
      if npm_packages_to_replace.contains(&parsed.specifier.name) {
        element.remove();
      }
    }
  }

  // append the new specifiers
  if !urls_to_add.is_empty() {
    let root_obj = root_node.object_value_or_set();
    let plugins = root_obj.array_value_or_set("plugins");
    plugins.ensure_multiline();
    for url in urls_to_add {
      plugins.append(json!(url.as_str()));
    }
  }

  Ok(root_node.to_string())
}

/// The text of each element in the config's own `plugins` array, which is
/// nothing for an element that isn't a string.
pub fn get_plugin_entries_in_config(file_text: &str) -> Result<Vec<Option<String>>, ParseConfigFileError> {
  let root_node = CstRootNode::parse(file_text, &Default::default())?;
  let Some(plugins) = root_node.object_value().and_then(|obj| obj.array_value("plugins")) else {
    return Ok(Vec::new());
  };
  Ok(
    plugins
      .elements()
      .into_iter()
      .map(|element| match element {
        CstNode::Leaf(CstLeafNode::StringLit(string_lit)) => string_lit.decoded_value().ok(),
        _ => None,
      })
      .collect(),
  )
}

/// A plugin to put in a config's `plugins` array.
pub struct PluginEntryToInsert {
  pub entry: String,
  /// Index of the element the array has now that this one goes ahead of. It
  /// goes after all of them without one.
  pub before_index: Option<usize>,
}

/// Inserts plugins into the config's `plugins` array, which is created when
/// the config doesn't have one. The plugins need to be in the order they go
/// in, so with the ones for the end of the array last.
pub fn insert_plugins_in_config(file_text: &str, plugins_to_insert: &[PluginEntryToInsert]) -> Result<String, ParseConfigFileError> {
  let root_node = CstRootNode::parse(file_text, &Default::default())?;
  if plugins_to_insert.is_empty() {
    return Ok(root_node.to_string());
  }
  let plugins = root_node.object_value_or_set().array_value_or_set("plugins");
  plugins.ensure_multiline();
  let element_count = plugins.elements().len();
  for (inserted_count, plugin) in plugins_to_insert.iter().enumerate() {
    match plugin.before_index.filter(|index| *index < element_count) {
      // everything inserted so far went ahead of this index
      Some(index) => plugins.insert(index + inserted_count, json!(plugin.entry.as_str())),
      None => plugins.append(json!(plugin.entry.as_str())),
    };
  }
  Ok(root_node.to_string())
}

pub struct AddPluginConfigBlocksResult {
  pub new_text: String,
  /// The config keys of the blocks that weren't added because the config file
  /// already has a property with that name.
  pub skipped_keys: Vec<String>,
}

/// Adds config blocks for plugins to the config file text, each a config key
/// and the block's value. A block goes ahead of the `excludes` and `plugins`
/// properties when the file has them, which is where `dprint init` puts the
/// config blocks of a new config file. A property the file already has is
/// left alone since it's not known how the user wants the two combined.
pub fn add_plugin_config_blocks(file_text: &str, blocks: &[(String, serde_json::Value)]) -> Result<AddPluginConfigBlocksResult, ParseConfigFileError> {
  let mut skipped_keys = Vec::new();
  if blocks.is_empty() {
    return Ok(AddPluginConfigBlocksResult {
      new_text: file_text.to_string(),
      skipped_keys,
    });
  }

  let root_node = CstRootNode::parse(file_text, &Default::default())?;
  let root_obj = root_node.object_value_or_set();
  for (config_key, config) in blocks {
    if root_obj.get(config_key).is_some() {
      skipped_keys.push(config_key.clone());
      continue;
    }
    let insert_index = ["excludes", "plugins"]
      .into_iter()
      .filter_map(|name| root_obj.get(name))
      .map(|prop| prop.property_index())
      .min();
    let value = to_cst_input(config.clone());
    match insert_index {
      Some(index) => root_obj.insert(index, config_key, value),
      None => root_obj.append(config_key, value),
    };
  }

  Ok(AddPluginConfigBlocksResult {
    new_text: root_node.to_string(),
    skipped_keys,
  })
}

#[derive(Default)]
pub struct ApplyConfigChangesResult {
  pub new_text: String,
  pub diagnostics: Vec<String>,
}

pub fn apply_config_changes(file_text: &str, plugin_key: &str, changes: &[ConfigChange]) -> ApplyConfigChangesResult {
  let mut diagnostics = Vec::new();
  let root_node = match CstRootNode::parse(file_text, &Default::default()) {
    Ok(root_node) => root_node,
    Err(err) => {
      diagnostics.push(format!("Failed applying change since config file failed to parse: {}", error_to_string(&err)));
      return ApplyConfigChangesResult {
        new_text: file_text.to_string(),
        diagnostics,
      };
    }
  };
  let root_obj = root_node.object_value_or_set();

  for change in changes {
    let Some(plugin_obj) = root_obj.object_value(plugin_key) else {
      return Default::default();
    };
    match &change.kind {
      ConfigChangeKind::Add(value) => {
        if let Err(err) = apply_add(plugin_obj, &change.path, value) {
          diagnostics.push(format!("Failed adding item at path '{}': {}", display_path(plugin_key, &change.path), err));
        }
      }
      ConfigChangeKind::Set(value) => {
        if let Err(err) = apply_set(plugin_obj, &change.path, value) {
          diagnostics.push(format!("Failed setting item at path '{}': {}", display_path(plugin_key, &change.path), err));
        }
      }
      ConfigChangeKind::Remove => {
        if let Err(err) = apply_remove(plugin_obj, &change.path) {
          diagnostics.push(format!("Failed removing item at path '{}': {}", display_path(plugin_key, &change.path), err));
        }
      }
    };
  }

  ApplyConfigChangesResult {
    new_text: root_node.to_string(),
    diagnostics,
  }
}

fn display_path(plugin_key: &str, path: &[ConfigChangePathItem]) -> String {
  let mut text = plugin_key.to_string();
  for path in path {
    match path {
      ConfigChangePathItem::String(key) => {
        text.push('.');
        text.push_str(key);
      }
      ConfigChangePathItem::Number(index) => {
        text.push('[');
        text.push_str(&index.to_string());
        text.push(']');
      }
    }
  }
  text
}

fn apply_add(plugin_obj: CstObject, path: &[ConfigChangePathItem], value: &ConfigKeyValue) -> Result<(), String> {
  let mut current_node: CstNode = plugin_obj.into();
  for (path_index, path_item) in path.iter().enumerate() {
    match path_item {
      ConfigChangePathItem::String(key) => {
        if path_index == path.len() - 1 {
          let maybe_array_prop = current_node.as_object().and_then(|obj| obj.array_value(key));
          match maybe_array_prop {
            Some(array) => {
              array.append(config_value_to_cst_json(value));
              return Ok(());
            }
            None => {
              if let Some(obj) = current_node.as_object() {
                obj.append(key, config_value_to_cst_json(value));
                return Ok(());
              } else {
                return Err(format!(
                  "Unsupported. Could not add into {:?} with string key '{}'",
                  current_node.to_string(),
                  key
                ));
              }
            }
          }
        } else {
          let property = current_node
            .as_object()
            .and_then(|obj| obj.get(key))
            .ok_or_else(|| format!("Expected property '{}'.", key))?;
          let value = property.value().ok_or_else(|| format!("Expected value for property '{}'.", key))?;
          current_node = value;
        }
      }
      ConfigChangePathItem::Number(array_index) => {
        let array_index = *array_index;
        let array = current_node.as_array().ok_or_else(|| "Expected array.".to_string())?;
        if path_index == path.len() - 1 {
          array.insert(array_index, config_value_to_cst_json(value));
          return Ok(());
        } else {
          let mut elements = array.elements();
          if array_index >= elements.len() {
            return Err(format!("Expected array index '{}' to be less than the length of the array.", array_index));
          }
          current_node = elements.remove(array_index);
        }
      }
    }
  }

  Err("Failed to discover item to add to.".to_string())
}

fn apply_set(plugin_obj: CstObject, path: &[ConfigChangePathItem], value: &ConfigKeyValue) -> Result<(), String> {
  fn replace_node(node: CstNode, value: CstInputValue) -> Result<(), String> {
    match node {
      CstNode::Container(n) => match n {
        CstContainerNode::Root(_) => unreachable!(),
        CstContainerNode::Array(n) => {
          n.replace_with(value);
        }
        CstContainerNode::Object(n) => {
          n.replace_with(value);
        }
        CstContainerNode::ObjectProp(_) => {
          return Err("Cannot replace an object property.".to_string());
        }
      },
      CstNode::Leaf(n) => match n {
        CstLeafNode::BooleanLit(n) => {
          n.replace_with(value);
        }
        CstLeafNode::NullKeyword(n) => {
          n.replace_with(value);
        }
        CstLeafNode::NumberLit(n) => {
          n.replace_with(value);
        }
        CstLeafNode::StringLit(n) => {
          n.replace_with(value);
        }
        CstLeafNode::WordLit(n) => {
          n.replace_with(value);
        }
        CstLeafNode::Token(_) | CstLeafNode::Whitespace(_) | CstLeafNode::Newline(_) | CstLeafNode::Comment(_) => unreachable!(),
      },
    }
    Ok(())
  }

  let mut current_node: CstNode = plugin_obj.into();
  for (path_index, path_item) in path.iter().enumerate() {
    match path_item {
      ConfigChangePathItem::String(key) => {
        let property = current_node
          .as_object()
          .and_then(|obj| obj.get(key))
          .ok_or_else(|| format!("Expected property '{}'.", key))?;
        let property_value = property.value().ok_or_else(|| format!("Expected value for property '{}'.", key))?;
        if path_index == path.len() - 1 {
          return replace_node(property_value, config_value_to_cst_json(value));
        } else {
          current_node = property_value;
        }
      }
      ConfigChangePathItem::Number(array_index) => {
        let array_index = *array_index;
        let array = current_node.as_array().ok_or_else(|| "Expected array.".to_string())?;
        let mut elements = array.elements();
        if array_index >= elements.len() {
          return Err(format!("Expected array index '{}' to be less than the length of the array.", array_index));
        }
        let element = elements.remove(array_index);
        if path_index == path.len() - 1 {
          return replace_node(element, config_value_to_cst_json(value));
        } else {
          current_node = element;
        }
      }
    }
  }

  Err("Failed to discover item to set.".to_string())
}

fn apply_remove(plugin_obj: CstObject, path: &[ConfigChangePathItem]) -> Result<(), String> {
  let mut current_node: CstNode = plugin_obj.into();
  for (path_index, path_item) in path.iter().enumerate() {
    match path_item {
      ConfigChangePathItem::String(key) => {
        let obj = current_node.as_object().ok_or_else(|| format!("Expected object for property '{}'.", key))?;
        let property = obj.get(key).ok_or_else(|| format!("Expected property '{}'.", key))?;
        if path_index == path.len() - 1 {
          property.remove();
          return Ok(());
        } else {
          current_node = property.value().ok_or_else(|| format!("Failed to find value for property '{}'.", key))?;
        }
      }
      ConfigChangePathItem::Number(array_index) => {
        let array_index = *array_index;
        let array = current_node.as_array().ok_or_else(|| "Expected array.".to_string())?;
        let mut elements = array.elements();
        if array_index >= elements.len() {
          return Err(format!("Expected array index '{}' to be less than the length of the array.", array_index));
        }
        let element = elements.remove(array_index);
        if path_index == path.len() - 1 {
          element.remove();
          return Ok(());
        } else {
          current_node = element;
        }
      }
    }
  }

  Err("Failed to discover item to remove.".to_string())
}

fn config_value_to_cst_json(value: &ConfigKeyValue) -> CstInputValue {
  match value {
    ConfigKeyValue::Bool(value) => CstInputValue::Bool(*value),
    ConfigKeyValue::Number(value) => CstInputValue::Number(value.to_string()),
    ConfigKeyValue::String(value) => CstInputValue::String(value.clone()),
    ConfigKeyValue::Array(values) => CstInputValue::Array(values.iter().map(config_value_to_cst_json).collect()),
    ConfigKeyValue::Object(values) => CstInputValue::Object(values.iter().map(|(key, value)| (key.clone(), config_value_to_cst_json(value))).collect()),
    ConfigKeyValue::Null => CstInputValue::Null,
  }
}

#[cfg(test)]
mod test {
  use dprint_core::configuration::ConfigKeyMap;
  use pretty_assertions::assert_eq;

  use super::*;

  #[test]
  fn insert_plugins_in_config_puts_them_ahead_of_the_elements_they_go_before() {
    let to_insert = |entry: &str, before_index: Option<usize>| PluginEntryToInsert {
      entry: entry.to_string(),
      before_index,
    };
    let file_text = r#"{
  "plugins": [
    // the first one
    "a",
    "b"
  ]
}
"#;
    assert_eq!(
      get_plugin_entries_in_config(file_text).unwrap(),
      vec![Some("a".to_string()), Some("b".to_string())]
    );
    assert_eq!(
      insert_plugins_in_config(
        file_text,
        &[to_insert("1", Some(0)), to_insert("2", Some(0)), to_insert("3", Some(1)), to_insert("4", None)]
      )
      .unwrap(),
      r#"{
  "plugins": [
    "1",
    "2",
    // the first one
    "a",
    "3",
    "b",
    "4"
  ]
}
"#
    );
    // an index the array doesn't have is the end of it
    assert_eq!(
      insert_plugins_in_config("{\n}\n", &[to_insert("1", Some(2))]).unwrap(),
      "{\n  \"plugins\": [\n    \"1\"\n  ]\n}\n"
    );
    assert_eq!(get_plugin_entries_in_config("{\n}\n").unwrap(), Vec::new());
  }

  #[test]
  fn add_plugin_config_blocks_adds_them_ahead_of_the_excludes_and_plugins() {
    let result = add_plugin_config_blocks(
      r#"{
  // comment
  "typescript": {
  },
  "excludes": [],
  "plugins": [
    "https://plugins.dprint.dev/typescript-0.17.2.wasm"
  ]
}
"#,
      &[
        ("json".to_string(), serde_json::json!({ "indentWidth": 2 })),
        ("typescript".to_string(), serde_json::json!({ "lineWidth": 80 })),
        ("markdown".to_string(), serde_json::json!({ "associations": ["!**/*.mdx"] })),
      ],
    )
    .unwrap();
    // the property the file already had wasn't touched
    assert_eq!(result.skipped_keys, vec!["typescript".to_string()]);
    assert_eq!(
      result.new_text,
      r#"{
  // comment
  "typescript": {
  },
  "json": {
    "indentWidth": 2
  },
  "markdown": {
    "associations": ["!**/*.mdx"]
  },
  "excludes": [],
  "plugins": [
    "https://plugins.dprint.dev/typescript-0.17.2.wasm"
  ]
}
"#
    );
  }

  #[test]
  fn add_plugin_config_blocks_appends_them_without_excludes_or_plugins() {
    let result = add_plugin_config_blocks("{\n}\n", &[("json".to_string(), serde_json::json!({ "indentWidth": 2 }))]).unwrap();
    assert!(result.skipped_keys.is_empty());
    assert_eq!(result.new_text, "{\n  \"json\": {\n    \"indentWidth\": 2\n  }\n}\n");

    // nothing to add
    let result = add_plugin_config_blocks("{ not parsed", &[]).unwrap();
    assert_eq!(result.new_text, "{ not parsed");
  }

  #[test]
  fn is_change_covers_version_bumps_and_moves_to_npm() {
    use crate::utils::NpmSpecifier;

    let url = |version: &str| PluginSourceReference::new_remote_from_str(&format!("https://plugins.dprint.dev/json-{}.wasm", version));
    let npm = |version: &str| PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "@dprint/json".to_string(),
          version: Some(version.to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };
    let info = |old_version: &str, old_reference, new_version: &str, new_reference| PluginUpdateInfo {
      name: "json".to_string(),
      old_version: old_version.to_string(),
      old_reference,
      new_version: new_version.to_string(),
      new_reference,
    };

    // a version bump, with or without a source move
    assert!(info("1.0.0", url("1.0.0"), "1.1.0", url("1.1.0")).is_change());
    assert!(info("1.0.0", url("1.0.0"), "1.1.0", npm("1.1.0")).is_change());
    // a move to npm at the same version — otherwise nobody on the latest
    // version would ever make the move
    assert!(info("1.0.0", url("1.0.0"), "1.0.0", npm("1.0.0")).is_change());
    // nothing to do
    assert!(!info("1.0.0", url("1.0.0"), "1.0.0", url("1.0.0")).is_change());
    assert!(!info("1.0.0", npm("1.0.0"), "1.0.0", npm("1.0.0")).is_change());
    // a url that differs at the same version is left alone — the entry may not
    // even be in this config file
    assert!(!info("1.0.0", url("1.0.0"), "1.0.0", url("other")).is_change());
  }

  #[test]
  fn get_and_replace_extends() {
    assert_eq!(get_extends_in_config(r#"{ "extends": "a" }"#).unwrap(), vec!["a"]);
    assert_eq!(get_extends_in_config(r#"{ "extends": ["a", 1, "b"] }"#).unwrap(), vec!["a", "b"]);
    assert!(get_extends_in_config(r#"{ "plugins": ["a"] }"#).unwrap().is_empty());

    assert_eq!(replace_extends_in_config(r#"{ "extends": "a" }"#, "a", "b"), r#"{ "extends": "b" }"#);
    assert_eq!(
      replace_extends_in_config(
        r#"{
  // comment
  "extends": ["a", "c", "a"],
  "plugins": ["a"]
}"#,
        "a",
        "b"
      ),
      r#"{
  // comment
  "extends": ["b", "c", "b"],
  "plugins": ["a"]
}"#
    );
    // nothing to replace
    assert_eq!(replace_extends_in_config(r#"{ "extends": "a" }"#, "c", "b"), r#"{ "extends": "a" }"#);
  }

  #[test]
  pub fn add_plugins_array_empty() {
    let final_text = add_plugins_to_config(
      r#"{
  "plugins": []
}"#,
      &[],
      &["value".to_string()],
    )
    .unwrap();

    assert_eq!(
      final_text,
      r#"{
  "plugins": [
    "value"
  ]
}"#
    );
  }

  #[test]
  pub fn add_plugins_array_empty_comment() {
    let final_text = add_plugins_to_config(
      r#"{
  "plugins": [
    // some comment
  ]
}"#,
      &[],
      &["value".to_string()],
    )
    .unwrap();

    assert_eq!(
      final_text,
      r#"{
  "plugins": [
    // some comment
    "value"
  ]
}"#
    );
  }

  #[test]
  pub fn add_plugins_not_empty() {
    let final_text = add_plugins_to_config(
      r#"{
  "plugins": [
    "some_value"
  ]
}"#,
      &[],
      &["value".to_string()],
    )
    .unwrap();

    assert_eq!(
      final_text,
      r#"{
  "plugins": [
    "some_value",
    "value"
  ]
}"#
    );
  }

  #[test]
  pub fn add_plugins_trailing_comma() {
    let final_text = add_plugins_to_config(
      r#"{
  "plugins": [
    "some_value",
  ]
}"#,
      &[],
      &["value".to_string()],
    )
    .unwrap();

    assert_eq!(
      final_text,
      r#"{
  "plugins": [
    "some_value",
    "value",
  ]
}"#
    );
  }

  #[test]
  pub fn add_plugins_trailing_comment() {
    let final_text = add_plugins_to_config(
      r#"{
  "plugins": [
    "some_value" // comment
  ]
}"#,
      &[],
      &["value".to_string()],
    )
    .unwrap();

    assert_eq!(
      final_text,
      r#"{
  "plugins": [
    "some_value", // comment
    "value"
  ]
}"#
    );
  }

  #[test]
  fn update_plugin_in_config_npm_rewrites_explicit_default_path_entry() {
    // user wrote `npm:foo@1.0.0/plugin.wasm` (explicit default path). The
    // PluginSourceReference normalizes the path to "plugin.wasm" and
    // display() strips it, so a naive string replace would leave a stale
    // `/plugin.wasm` suffix. The structural update should replace the whole
    // entry cleanly.
    use crate::plugins::PluginSourceReference;
    use crate::utils::NpmSpecifier;
    let npm = |v: &str| PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: Some(v.to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };
    let info = PluginUpdateInfo {
      name: "foo".to_string(),
      old_version: "1.0.0".to_string(),
      old_reference: npm("1.0.0"),
      new_version: "1.1.0".to_string(),
      new_reference: npm("1.1.0"),
    };
    let input = r#"{
  "plugins": [
    "npm:foo@1.0.0/plugin.wasm"
  ]
}"#;
    let expected = r#"{
  "plugins": [
    "npm:foo@1.1.0"
  ]
}"#;
    assert_eq!(update_plugin_in_config(input, &info), expected);
  }

  #[test]
  fn update_plugin_in_config_npm_rewrites_process_plugin_with_checksum() {
    // process plugins always carry a checksum; both the path and the
    // checksum need to be replaced as a single unit.
    use crate::plugins::PluginSourceReference;
    use crate::utils::NpmSpecifier;
    let npm = |v: &str, csum: &str| PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: Some(v.to_string()),
          path: "plugin.json".to_string(),
        },
        None,
      ),
      checksum: Some(csum.to_string()),
    };
    let info = PluginUpdateInfo {
      name: "foo".to_string(),
      old_version: "1.0.0".to_string(),
      old_reference: npm("1.0.0", "oldsum"),
      new_version: "1.1.0".to_string(),
      new_reference: npm("1.1.0", "newsum"),
    };
    let input = r#"{
  "plugins": [
    "npm:foo@1.0.0/plugin.json@oldsum"
  ]
}"#;
    let expected = r#"{
  "plugins": [
    "npm:foo@1.1.0/plugin.json@newsum"
  ]
}"#;
    assert_eq!(update_plugin_in_config(input, &info), expected);
  }

  #[test]
  fn update_plugin_in_config_npm_rewrites_duplicate_entries() {
    // a plugins array with two identical npm references — both should be
    // bumped, not just the first. Otherwise the next dprint config update
    // would flag the stale duplicate again.
    use crate::plugins::PluginSourceReference;
    use crate::utils::NpmSpecifier;
    let npm = |v: &str| PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: Some(v.to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };
    let info = PluginUpdateInfo {
      name: "foo".to_string(),
      old_version: "1.0.0".to_string(),
      old_reference: npm("1.0.0"),
      new_version: "1.1.0".to_string(),
      new_reference: npm("1.1.0"),
    };
    let input = r#"{
  "plugins": [
    "npm:foo@1.0.0",
    "npm:foo@1.0.0"
  ]
}"#;
    let expected = r#"{
  "plugins": [
    "npm:foo@1.1.0",
    "npm:foo@1.1.0"
  ]
}"#;
    assert_eq!(update_plugin_in_config(input, &info), expected);
  }

  #[test]
  fn update_plugin_in_config_npm_returns_file_unchanged_when_no_plugins_array() {
    // e.g. the plugin reference lives in an `extends`ed file, so this file
    // has no plugins array of its own. The previous fallback to file_text
    // .replace would search for the normalized display ("npm:foo@1.0.0")
    // anywhere in the text — including comments or other strings — and
    // potentially corrupt them.
    use crate::plugins::PluginSourceReference;
    use crate::utils::NpmSpecifier;
    let npm = |v: &str| PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: Some(v.to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };
    let info = PluginUpdateInfo {
      name: "foo".to_string(),
      old_version: "1.0.0".to_string(),
      old_reference: npm("1.0.0"),
      new_version: "1.1.0".to_string(),
      new_reference: npm("1.1.0"),
    };
    let input = r#"{
  "extends": "./shared.json",
  "//": "would have been corrupted by a textual replace of npm:foo@1.0.0"
}"#;
    assert_eq!(update_plugin_in_config(input, &info), input);
  }

  #[test]
  fn update_plugin_in_config_npm_leaves_other_entries_alone() {
    // a similarly-prefixed but distinct entry (different path) must not be
    // touched. A naive prefix-replace would have rewritten both.
    use crate::plugins::PluginSourceReference;
    use crate::utils::NpmSpecifier;
    let npm_wasm = |v: &str| PluginSourceReference {
      path_source: PathSource::new_npm(
        NpmSpecifier {
          name: "foo".to_string(),
          version: Some(v.to_string()),
          path: "plugin.wasm".to_string(),
        },
        None,
      ),
      checksum: None,
    };
    let info = PluginUpdateInfo {
      name: "foo".to_string(),
      old_version: "1.0.0".to_string(),
      old_reference: npm_wasm("1.0.0"),
      new_version: "1.1.0".to_string(),
      new_reference: npm_wasm("1.1.0"),
    };
    let input = r#"{
  "plugins": [
    "npm:foo@1.0.0",
    "npm:foo@1.0.0/plugin.json@somesum"
  ]
}"#;
    let expected = r#"{
  "plugins": [
    "npm:foo@1.1.0",
    "npm:foo@1.0.0/plugin.json@somesum"
  ]
}"#;
    assert_eq!(update_plugin_in_config(input, &info), expected);
  }

  #[test]
  fn add_plugins_to_config_replaces_all_matching_npm_entries() {
    // every existing entry for a replaced package (any version/path/checksum)
    // is dropped and the new specifier appended, while a different package and
    // a non-npm entry are left untouched — all in one parse.
    let input = r#"{
  "plugins": [
    "npm:foo@1.0.0",
    "https://plugins.dprint.dev/other.wasm",
    "npm:foo@2.0.0/plugin.json@abc",
    "npm:bar@1.0.0"
  ]
}"#;
    let expected = r#"{
  "plugins": [
    "https://plugins.dprint.dev/other.wasm",
    "npm:bar@1.0.0",
    "npm:foo@3.0.0"
  ]
}"#;
    assert_eq!(
      add_plugins_to_config(input, &["foo".to_string()], &["npm:foo@3.0.0".to_string()]).unwrap(),
      expected
    );
  }

  #[test]
  fn add_plugins_to_config_replace_with_no_match_only_appends() {
    let input = r#"{
  "plugins": [
    "npm:bar@1.0.0"
  ]
}"#;
    let expected = r#"{
  "plugins": [
    "npm:bar@1.0.0",
    "npm:foo@1.0.0"
  ]
}"#;
    assert_eq!(
      add_plugins_to_config(input, &["foo".to_string()], &["npm:foo@1.0.0".to_string()]).unwrap(),
      expected
    );
    // a replaced package whose only entry lives in an `extends`ed config (no
    // local plugins array) — nothing to remove and nothing to add, unchanged
    let extends = r#"{
  "extends": "./shared.json"
}"#;
    assert_eq!(add_plugins_to_config(extends, &["foo".to_string()], &[]).unwrap(), extends);
  }

  #[test]
  fn test_add_into_object() {
    // adding when there's a child element
    run_config_change_test(
      r#"{
  "plugin": {
    "other": 5
  }
}"#,
      &[ConfigChange {
        path: vec!["test".to_string().into()],
        kind: ConfigChangeKind::Add(ConfigKeyValue::Bool(true)),
      }],
      r#"{
  "plugin": {
    "other": 5,
    "test": true
  }
}"#,
      &[],
    );
    // adding when there's a child element with a trailing comma
    run_config_change_test(
      r#"{
  "plugin": {
    "other": 5,
  }
}"#,
      &[ConfigChange {
        path: vec!["test".to_string().into()],
        kind: ConfigChangeKind::Add(ConfigKeyValue::Bool(true)),
      }],
      r#"{
  "plugin": {
    "other": 5,
    "test": true,
  }
}"#,
      &[],
    );
    // adding when no child element exists
    run_config_change_test(
      r#"{
  "plugin": {
  }
}"#,
      &[
        ConfigChange {
          path: vec!["test".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Bool(true)),
        },
        ConfigChange {
          path: vec!["other".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Object(ConfigKeyMap::from([("test".to_string(), ConfigKeyValue::Bool(true))]))),
        },
      ],
      r#"{
  "plugin": {
    "test": true,
    "other": {
      "test": true
    }
  }
}"#,
      &[],
    );
  }

  #[test]
  fn test_add_into_array() {
    // adding when there's a child element
    run_config_change_test(
      r#"{
  "plugin": {
    "other": [
      "test"
    ]
  }
}"#,
      &[ConfigChange {
        path: vec!["other".to_string().into()],
        kind: ConfigChangeKind::Add(ConfigKeyValue::String("other".to_string())),
      }],
      r#"{
  "plugin": {
    "other": [
      "test",
      "other"
    ]
  }
}"#,
      &[],
    );
    // adding when there's a child element with a trailing comma
    run_config_change_test(
      r#"{
  "plugin": {
    "other": [
      "test",
    ]
  }
}"#,
      &[ConfigChange {
        path: vec!["other".to_string().into()],
        kind: ConfigChangeKind::Add(ConfigKeyValue::Number(5)),
      }],
      r#"{
  "plugin": {
    "other": [
      "test",
      5,
    ]
  }
}"#,
      &[],
    );
    // adding when no child element exists
    run_config_change_test(
      r#"{
  "plugin": {
    "other": [
    ],
    "array": [
      {
        "prop": {
        }
      },
      true,
    ]
  }
}"#,
      &[
        ConfigChange {
          path: vec!["other".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Bool(true)),
        },
        ConfigChange {
          path: vec!["other".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Object(ConfigKeyMap::from([("test".to_string(), ConfigKeyValue::Bool(true))]))),
        },
        ConfigChange {
          path: vec!["array".to_string().into(), 0.into(), "prop".to_string().into(), "sub".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Array(vec!["test".to_string().into()])),
        },
      ],
      r#"{
  "plugin": {
    "other": [
      true,
      {
        "test": true
      }
    ],
    "array": [
      {
        "prop": {
          "sub": ["test"]
        }
      },
      true,
    ]
  }
}"#,
      &[],
    );
  }

  #[test]
  fn test_set_values() {
    run_config_change_test(
      r#"{
  "plugin": {
    "other": 5
  }
}"#,
      &[ConfigChange {
        path: vec!["other".to_string().into()],
        kind: ConfigChangeKind::Set(ConfigKeyValue::Bool(true)),
      }],
      r#"{
  "plugin": {
    "other": true
  }
}"#,
      &[],
    );

    run_config_change_test(
      r#"{
  "plugin": {
    "other": [
      "value",
      5,
      2
    ],
    "next": {
      "asdf": [
        true,
        {
          "asdf": 5,
        }
      ]
    }
  }
}"#,
      &[
        ConfigChange {
          path: vec!["other".to_string().into()],
          kind: ConfigChangeKind::Set(ConfigKeyValue::Object(ConfigKeyMap::from([("test".to_string(), ConfigKeyValue::Bool(true))]))),
        },
        ConfigChange {
          path: vec!["next".to_string().into(), "asdf".to_string().into(), 1.into()],
          kind: ConfigChangeKind::Set(ConfigKeyValue::Array(vec![
            ConfigKeyValue::Bool(true),
            ConfigKeyValue::String("value".to_string()),
          ])),
        },
      ],
      r#"{
  "plugin": {
    "other": {
      "test": true
    },
    "next": {
      "asdf": [
        true,
        [true, "value"]
      ]
    }
  }
}"#,
      &[],
    );
  }

  #[test]
  fn test_remove_values() {
    run_config_change_test(
      r#"{
  "plugin": {
    "other": 5,
    "prop": [
      1,
      2
    ]
  }
}"#,
      &[
        ConfigChange {
          path: vec!["other".to_string().into()],
          kind: ConfigChangeKind::Remove,
        },
        ConfigChange {
          path: vec!["prop".to_string().into(), 0.into()],
          kind: ConfigChangeKind::Remove,
        },
      ],
      r#"{
  "plugin": {
    "prop": [
      2
    ]
  }
}"#,
      &[],
    );

    // remove and add
    run_config_change_test(
      r#"{
  "plugin": {
    "other": 5,
    "prop": [
      1,
      2
    ]
  }
}"#,
      &[
        ConfigChange {
          path: vec!["other".to_string().into()],
          kind: ConfigChangeKind::Remove,
        },
        ConfigChange {
          path: vec!["add".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Bool(true)),
        },
        ConfigChange {
          path: vec!["prop".to_string().into(), 0.into()],
          kind: ConfigChangeKind::Remove,
        },
        ConfigChange {
          path: vec!["prop".to_string().into()],
          kind: ConfigChangeKind::Add(ConfigKeyValue::Bool(false)),
        },
      ],
      r#"{
  "plugin": {
    "prop": [
      2,
      false
    ],
    "add": true
  }
}"#,
      &[],
    );
  }

  #[track_caller]
  fn run_config_change_test(file_text: &str, changes: &[ConfigChange], expected_text: &str, diagnostics: &[&str]) {
    let result = apply_config_changes(file_text, "plugin", changes);
    assert_eq!(result.diagnostics, diagnostics);
    assert_eq!(result.new_text, expected_text);
  }
}
