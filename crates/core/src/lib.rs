#![allow(clippy::bool_to_int_with_if)]
#![deny(clippy::print_stderr)]
#![deny(clippy::print_stdout)]
#![deny(clippy::unused_async)]

#[cfg(feature = "communication")]
pub mod communication;

#[cfg(feature = "formatting")]
pub mod formatting;

pub mod configuration;
pub mod plugins;

#[cfg(feature = "async_runtime")]
pub mod async_runtime;
