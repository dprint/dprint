mod confirm;
mod log_action_with_progress;
mod logger;
#[cfg(feature = "cli")]
mod multi_select;
mod output_sink;
mod progress_bars;
#[cfg(feature = "cli")]
mod prompt_terminal;
#[cfg(feature = "cli")]
mod select;
#[cfg(feature = "cli")]
mod settings_editor;

pub use confirm::*;
pub use log_action_with_progress::*;
pub use logger::*;
#[cfg(feature = "cli")]
pub use multi_select::*;
pub use output_sink::*;
pub use progress_bars::*;
#[cfg(feature = "cli")]
pub use prompt_terminal::*;
#[cfg(feature = "cli")]
pub use select::*;
#[cfg(feature = "cli")]
pub use settings_editor::*;

#[cfg(not(feature = "cli"))]
#[derive(Debug, thiserror::Error)]
pub enum PromptError {
  #[error(transparent)]
  TerminalRead(#[from] crate::utils::terminal::TerminalReadError),
  #[error("Failed reading key press")]
  ReadKeyTask(#[source] tokio::task::JoinError),
  #[error("Confirmation cancelled.")]
  ConfirmationCancelled,
  #[error("Selection cancelled.")]
  SelectionCancelled,
  #[cfg(test)]
  #[error("{0}")]
  Script(String),
}
