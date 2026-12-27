//! Chat coordinator and presenter for the desktop.
//!
//! The coordinator stays on the Slint event thread. It owns one shared
//! `Authoring` across login generations, one fresh `Session`/`Models`/driver
//! and sync scheduler set per login, and never holds a mutable state borrow
//! across UI, model or driver callbacks.

mod actions;
mod alerts;
#[cfg(native_media)]
mod calls;
mod commands;
mod coordinator;
mod events;
mod files;
mod messages;
#[cfg(any(target_os = "linux", windows))]
mod paste;
mod pictures;
mod publish;
mod read;
mod rooms;
mod search;
mod send;
mod shared;
#[cfg(target_os = "linux")]
mod spelling;
mod state;
mod timers;
mod update;
#[cfg(native_media)]
mod voice;

#[cfg(test)]
mod tests;

pub use coordinator::{ChatCoordinator, make_chat};
