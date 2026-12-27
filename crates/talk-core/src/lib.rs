//! UI-independent chat state and sync decisions for Nextcloud Talk.
//!
//! The core crate is the single owner of mutable session state. It uses
//! `talk-api` operations and response types directly, keeps side effects
//! explicit, and never depends on Slint, storage or a global runtime.

#![forbid(unsafe_code)]

pub mod application;
pub use application::Application;
pub mod composer;
pub mod driver;
mod list;
pub mod rooms;
pub mod session;
pub mod sync;
pub mod timeline;
pub use talk_api;
