mod deserialize_config;
mod editor_state;
mod get_global_config;
#[cfg(feature = "cli")]
mod get_init_config_file_text;
mod get_plugin_config_map;
#[cfg(feature = "cli")]
mod init_plugin_options;
mod init_preferences;
mod manipulation;
mod resolve_config;
mod resolve_main_config_path;
mod resolve_npm_extends;
mod settings;
mod types;

pub use deserialize_config::*;
pub use editor_state::*;
pub use get_global_config::*;
#[cfg(feature = "cli")]
pub use get_init_config_file_text::*;
pub use get_plugin_config_map::*;
#[cfg(feature = "cli")]
pub use init_plugin_options::*;
pub use init_preferences::*;
pub use manipulation::*;
pub use resolve_config::*;
pub use resolve_main_config_path::ConfigFileOnAnotherMachineError;
pub use resolve_main_config_path::DOT_CONFIG_DIR_NAME;
pub use resolve_main_config_path::DOT_CONFIG_FILE_NAMES;
pub use resolve_main_config_path::GLOBAL_CONFIG_FILE_NAMES;
pub use resolve_main_config_path::POSSIBLE_CONFIG_FILE_NAMES;
pub use resolve_main_config_path::ResolveMainConfigPathError;
pub use resolve_main_config_path::ResolvedConfigPathWithText;
pub use resolve_main_config_path::ensure_allows_reading_config_file;
pub use resolve_main_config_path::get_config_file_found_path;
pub use resolve_main_config_path::get_config_file_lookup;
pub use resolve_main_config_path::get_default_config_file_in_ancestor_directories;
pub use resolve_main_config_path::get_dot_config_file_paths;
pub use resolve_main_config_path::get_specified_config_path;
pub use resolve_main_config_path::is_dot_config_dir;
pub use resolve_main_config_path::is_dot_config_dir_name;
pub use resolve_main_config_path::is_file_url;
pub use resolve_main_config_path::resolve_config_file_dirs_at_path;
pub use resolve_main_config_path::resolve_global_config_dir;
pub use resolve_main_config_path::resolve_global_config_dir_path;
pub use resolve_main_config_path::resolve_global_config_file_path;
pub use resolve_main_config_path::resolve_global_config_path_and_text;
pub use resolve_main_config_path::resolve_global_config_path_and_text_at_path_root;
pub use resolve_main_config_path::resolve_main_config_path_and_bytes;
pub use resolve_npm_extends::NpmExtendsResolver;
pub use resolve_npm_extends::ResolveNpmExtendsError;
pub use settings::*;
pub use types::*;

pub(super) fn to_cst_input(value: serde_json::Value) -> jsonc_parser::cst::CstInputValue {
  use jsonc_parser::cst::CstInputValue;
  use serde_json::Value;

  match value {
    Value::Null => CstInputValue::Null,
    Value::Bool(value) => CstInputValue::Bool(value),
    Value::Number(value) => CstInputValue::Number(value.to_string()),
    Value::String(value) => CstInputValue::String(value),
    Value::Array(values) => CstInputValue::Array(values.into_iter().map(to_cst_input).collect()),
    Value::Object(entries) => CstInputValue::Object(entries.into_iter().map(|(key, value)| (key, to_cst_input(value))).collect()),
  }
}
