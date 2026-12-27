#[cfg(target_os = "linux")]
mod autostart;
#[path = "../../../talk-api/tests/support/mod.rs"]
mod http;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
#[path = "../common/root.rs"]
mod root;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
mod saved;
mod support;
mod temporary;

use std::time::Duration;

use i_slint_backend_testing::init_integration_test_with_system_time;
use slint::{ComponentHandle, Timer, TimerMode};
use talk_desktop::Desktop;
use talk_desktop::host::NativeNotice;

#[test]
fn headless_account_flows() {
    init_integration_test_with_system_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");
    let runtime_handle = runtime.handle().clone();
    let ui = Desktop::new().expect("testing backend must create Desktop");
    ui.set_native_host(true);
    ui.show().expect("testing backend must show Desktop");

    let watchdog = Timer::default();
    watchdog.start(TimerMode::SingleShot, Duration::from_secs(25), || {
        panic!("account flows timed out");
    });
    slint::spawn_local(async move {
        let notice = NativeNotice::new(&ui);
        temporary::run(&ui, &runtime_handle, &notice).await;
        #[cfg(any(target_os = "linux", windows, target_os = "android"))]
        saved::run(&ui, &runtime_handle, &notice).await;
        #[cfg(target_os = "linux")]
        autostart::run(&ui, &runtime_handle, &notice).await;
        slint::quit_event_loop().ok();
    })
    .expect("spawn flow driver");
    slint::run_event_loop().expect("run Slint test event loop");
    watchdog.stop();
}
