mod config;
mod editor;
mod formatting;
mod general;
#[cfg(test)]
mod init_spec_tests;
mod lsp;
mod no_config;
mod not_formatted_messages;
mod process_plugin_approval;
pub(crate) mod replace_executable;
mod scope_container;
mod upgrade;
#[cfg(target_os = "windows")]
mod windows_install;

pub use config::*;
pub use editor::*;
pub use formatting::*;
pub use general::*;
pub use lsp::*;
pub(crate) use process_plugin_approval::allow_process_plugins_in_editors as allow_process_plugins_in_editors_for_config;
pub use process_plugin_approval::set_up_and_allow_process_plugins_in_editors;
pub use upgrade::*;
#[cfg(target_os = "windows")]
pub use windows_install::*;
