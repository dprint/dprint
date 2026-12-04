#[cfg(any(feature = "process", feature = "wasm"))]
mod plugin_handler;
#[cfg(any(feature = "process", feature = "wasm"))]
mod plugin_info;
mod same_text;

#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "wasm")]
pub mod wasm;

#[cfg(any(feature = "process", feature = "wasm"))]
pub use plugin_handler::*;
#[cfg(any(feature = "process", feature = "wasm"))]
pub use plugin_info::*;
pub use same_text::is_same_text;
