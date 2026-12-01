mod compile;
mod instance;
mod load_instance;
mod plugin;
mod setup_wasm_plugin;
mod thread_stack;

pub use compile::*;
pub use instance::WasmError;
use instance::*;
pub use load_instance::WASM_PLUGIN_THREAD_STACK_SIZE;
pub use load_instance::WasmModuleCreator;
pub use load_instance::precompile_compatibility_hash;
use load_instance::*;
pub use plugin::*;
pub use setup_wasm_plugin::*;
