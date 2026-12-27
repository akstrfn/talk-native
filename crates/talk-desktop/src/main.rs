use std::process::ExitCode;

use talk_desktop::chat;
use talk_desktop::host::{self, HostError};
use talk_desktop::launch::{LaunchMode, USAGE};

fn main() -> ExitCode {
    match LaunchMode::parse_from_env() {
        LaunchMode::Help => {
            eprint!("{USAGE}");
            ExitCode::SUCCESS
        }
        LaunchMode::Invalid => {
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
        mode @ (LaunchMode::Saved | LaunchMode::SessionOnly | LaunchMode::Autostart) => {
            match host::run_desktop(mode, chat::make_chat) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    let message = failure_message(&error);
                    eprintln!("{message}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// Fixed, safe failure text for each host error class. Never formats inner
/// platform errors, configuration messages, paths or service details.
fn failure_message(error: &HostError) -> &'static str {
    match error {
        HostError::UnsupportedLaunchMode => "Talk Native desktop failed: unsupported launch mode.",
        HostError::UnsupportedSavedLaunch => {
            "Talk Native desktop failed: saved profile launches are not supported on this platform."
        }
        HostError::ProfileSourceMismatch => {
            "Talk Native desktop failed: profile source does not match the launch mode."
        }
        HostError::Configuration(_) => "Talk Native desktop failed: invalid desktop configuration.",
        HostError::Runtime => "Talk Native desktop failed: could not start the desktop runtime.",
        HostError::Platform(_) => "Talk Native desktop failed: desktop platform unavailable.",
        HostError::ShutdownFailed => "Talk Native desktop failed: profile or shutdown failure.",
    }
}
