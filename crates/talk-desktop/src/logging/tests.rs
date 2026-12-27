//! The writer and Slint backend are process-wide. Run only the chosen
//! scenario with a temporary state directory, even under parallel cargo test.
#[path = "../../tests/common/root.rs"]
mod root;

use std::{env, fs, process::Command, time::Duration};

pub(crate) fn saved_log(name: &str, exercise: impl FnOnce(), check: impl FnOnce(&str)) {
    if env::var("TALK_TEST_LOG_CHILD").as_deref() == Ok(name) {
        super::run(crate::launch::LaunchMode::Saved, || {
            let start = std::time::Instant::now();
            while super::location() == "off" {
                assert!(
                    start.elapsed() < Duration::from_secs(3),
                    "writer unavailable"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            exercise();
            Ok(())
        })
        .unwrap();
        return;
    }

    let state = root::TempRoot::new("log");
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("XDG_STATE_HOME", state.path())
        .env("TALK_TEST_LOG_CHILD", name)
        .env_remove("TALK_LOG")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    check(&fs::read_to_string(state.path().join("nextcloud-talk-slint/desktop.log")).unwrap());
}
