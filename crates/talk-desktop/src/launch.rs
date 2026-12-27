//! Desktop launch options and usage text.
//!
//! The parser preserves the historical desktop startup contract: no arguments
//! and `--saved` select saved mode, `--session-only` keeps accounts in memory,
//! `--autostart` marks a login launch and `--help` prints usage with success.
//! It never reads a profile, environment directory or credential store.

use std::ffi::{OsStr, OsString};

pub const USAGE: &str = "Usage: nextcloud-talk-native [--session-only | --saved | --autostart]\nReal messages and server changes. Saved mode (default) uses the local profile and system credential store; --session-only keeps accounts in memory.\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    Saved,
    SessionOnly,
    Autostart,
    Help,
    Invalid,
}

impl LaunchMode {
    /// Interpret the arguments after argv[0]. Only an exact single option is
    /// accepted; extra arguments, empty values and unknown options are usage
    /// errors rather than falling back to saved mode.
    pub fn parse<I>(args: I) -> Self
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut args = args.into_iter();
        let Some(first) = args.next() else {
            return Self::Saved;
        };
        if args.next().is_some() {
            return Self::Invalid;
        }
        if first == OsStr::new("--saved") {
            Self::Saved
        } else if first == OsStr::new("--session-only") {
            Self::SessionOnly
        } else if first == OsStr::new("--autostart") {
            Self::Autostart
        } else if first == OsStr::new("--help") {
            Self::Help
        } else {
            Self::Invalid
        }
    }

    pub fn parse_from_env() -> Self {
        Self::parse(std::env::args_os().skip(1))
    }

    pub fn uses_saved_profile(self) -> bool {
        matches!(self, Self::Saved | Self::Autostart)
    }

    pub fn autostart(self) -> bool {
        matches!(self, Self::Autostart)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> LaunchMode {
        LaunchMode::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn preserves_default_and_explicit_launch_modes() {
        assert_eq!(parse(&[]), LaunchMode::Saved);
        assert_eq!(parse(&["--saved"]), LaunchMode::Saved);
        assert_eq!(parse(&["--session-only"]), LaunchMode::SessionOnly);
        assert_eq!(parse(&["--autostart"]), LaunchMode::Autostart);
        assert_eq!(parse(&["--help"]), LaunchMode::Help);

        assert!(parse(&[]).uses_saved_profile());
        assert!(parse(&["--saved"]).uses_saved_profile());
        assert!(parse(&["--autostart"]).uses_saved_profile());
        assert!(parse(&["--autostart"]).autostart());
        assert!(!parse(&["--session-only"]).uses_saved_profile());
        assert!(!parse(&["--saved"]).autostart());
        assert!(!parse(&["--session-only"]).autostart());
    }

    #[test]
    fn rejects_extra_empty_unknown_and_non_utf8_arguments() {
        for args in [
            vec![""],
            vec!["--unknown"],
            vec!["--saved", "--session-only"],
            vec!["--autostart", "extra"],
            vec!["--session-only", "unexpected"],
            vec!["--help", "extra"],
        ] {
            assert_eq!(parse(&args), LaunchMode::Invalid, "args: {args:?}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8 = OsString::from_vec(vec![0xff]);
            assert_eq!(LaunchMode::parse([non_utf8]), LaunchMode::Invalid);
        }
    }

    #[test]
    fn usage_names_every_desktop_launch_option() {
        for option in ["--session-only", "--saved", "--autostart"] {
            assert!(USAGE.contains(option));
        }
        assert!(USAGE.starts_with("Usage: nextcloud-talk-native"));
    }
}
