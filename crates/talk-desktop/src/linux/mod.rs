//! Linux-only desktop service boundaries.
//!
//! Private D-Bus connections and the Secret Service credential backend are
//! wired here; no runtime or connection is created at module load.

pub mod autostart;
pub mod bus;
pub(crate) mod file_drop;
pub mod secrets;
pub(crate) mod services;
pub mod tray;

#[cfg(test)]
mod secret_tests;
