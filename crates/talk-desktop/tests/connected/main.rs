//! Standalone connected B2 acceptance integration binary.
//!
//! One Slint software testing backend and one event loop run the real host
//! lifecycle, real Login Flow v2 fixture, and real production chat factory
//! (`talk_desktop::chat::make_chat`) against a synthetic numeric-loopback
//! server. The independent watchdog starts before the backend/event loop.

#[path = "../../../talk-api/tests/support/mod.rs"]
mod support;

mod fixture;
mod harness;
mod scenario;

use std::time::Duration;

use talk_desktop::chat::make_chat;

#[test]
fn connected_b2_real_factory_acceptance() {
    let watchdog = harness::Watchdog::start(
        "connected_b2_real_factory_acceptance",
        Duration::from_secs(45),
    );
    harness::init(false);
    scenario::run(make_chat);
    watchdog.stop();
}
