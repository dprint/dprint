mod file_encoding;
#[cfg(any(feature = "process", feature = "wasm"))]
mod format_diagnostics;
#[cfg(any(feature = "process", feature = "wasm"))]
mod plugin_handler;
#[cfg(any(feature = "process", feature = "wasm"))]
mod plugin_info;
mod same_text;

#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "wasm")]
pub mod wasm;

pub use file_encoding::DecodeFileError;
pub use file_encoding::FileEncoding;
pub use file_encoding::decode_file_bytes;
#[cfg(feature = "bumpalo")]
pub use file_encoding::decode_file_bytes_in;
pub use file_encoding::format_file_bytes_as_text;
#[cfg(any(feature = "process", feature = "wasm"))]
pub use format_diagnostics::*;
#[cfg(any(feature = "process", feature = "wasm"))]
pub use plugin_handler::*;
#[cfg(any(feature = "process", feature = "wasm"))]
pub use plugin_info::*;
pub use same_text::is_same_text;
