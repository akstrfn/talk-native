//! Launch environment resolution for Linux saved desktop profiles.
//!
//! Callers inject environment values so tests never read host variables or
//! paths. Production Linux resolves the historical profile file and explicit
//! D-Bus session address once before constructing a store or backend.
//! Windows and Android supply their own platform-specific profile sources.

#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
const CONFIG_ORGANIZATION: &str = "Nextcloud";
#[cfg(target_os = "linux")]
const CONFIG_FILE: &str = "NextcloudTalkQtNative.conf";

/// Raw environment values relevant to Linux saved and autostart launches.
/// Other hosts ignore these values.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostEnvironment {
    #[cfg(target_os = "linux")]
    xdg_config_home: Option<OsString>,
    #[cfg(target_os = "linux")]
    home: Option<OsString>,
    #[cfg(target_os = "linux")]
    dbus_session_bus_address: Option<OsString>,
}

impl HostEnvironment {
    #[doc(hidden)]
    pub fn new(
        xdg_config_home: Option<OsString>,
        home: Option<OsString>,
        dbus_session_bus_address: Option<OsString>,
    ) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                xdg_config_home,
                home,
                dbus_session_bus_address,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = xdg_config_home;
            let _ = home;
            let _ = dbus_session_bus_address;
            Self {}
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_process() -> Self {
        Self::new(
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("HOME"),
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS"),
        )
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn resolve_saved(&self) -> Result<SavedEnvironment, LaunchPathError> {
        resolve_saved_environment(self)
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedEnvironment {
    pub(crate) config_home: PathBuf,
    pub(crate) config_file: PathBuf,
    pub(crate) bus_address: String,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaunchPathError {
    MissingHome,
    RelativeHome,
    InvalidPath,
}

#[cfg(target_os = "linux")]
impl LaunchPathError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::MissingHome => "An absolute configuration directory is required.",
            Self::RelativeHome => "HOME is not an absolute path.",
            Self::InvalidPath => "The configuration directory contains invalid characters.",
        }
    }
}

#[cfg(target_os = "linux")]
fn absolute_config_home(value: &OsStr) -> Result<Option<PathBuf>, LaunchPathError> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.to_string_lossy().contains('\0') {
        return Err(LaunchPathError::InvalidPath);
    }
    let path = Path::new(value);
    if !path.is_absolute() {
        return Ok(None);
    }
    Ok(Some(path.to_path_buf()))
}

#[cfg(target_os = "linux")]
fn home_config_home(home: Option<&OsStr>) -> Result<PathBuf, LaunchPathError> {
    let Some(home) = home else {
        return Err(LaunchPathError::MissingHome);
    };
    if home.is_empty() {
        return Err(LaunchPathError::MissingHome);
    }
    if home.to_string_lossy().contains('\0') {
        return Err(LaunchPathError::InvalidPath);
    }
    let path = Path::new(home);
    if !path.is_absolute() {
        return Err(LaunchPathError::RelativeHome);
    }
    Ok(path.join(".config"))
}

#[cfg(target_os = "linux")]
pub(crate) fn resolve_saved_environment(
    env: &HostEnvironment,
) -> Result<SavedEnvironment, LaunchPathError> {
    let config_home = match env.xdg_config_home.as_deref() {
        Some(value) => match absolute_config_home(value)? {
            Some(path) => path,
            None => home_config_home(env.home.as_deref())?,
        },
        None => home_config_home(env.home.as_deref())?,
    };
    let config_file = config_home.join(CONFIG_ORGANIZATION).join(CONFIG_FILE);
    if !config_file.is_absolute() || config_file.to_string_lossy().contains('\0') {
        return Err(LaunchPathError::InvalidPath);
    }
    let bus_address = env
        .dbus_session_bus_address
        .as_deref()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned();
    Ok(SavedEnvironment {
        config_home,
        config_file,
        bus_address,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    fn environment(xdg: Option<&str>, home: Option<&str>, bus: Option<&str>) -> HostEnvironment {
        HostEnvironment::new(
            xdg.map(OsString::from),
            home.map(OsString::from),
            bus.map(OsString::from),
        )
    }

    #[test]
    fn absolute_xdg_wins_and_uses_the_historical_profile_name() {
        let saved = resolve_saved_environment(&environment(
            Some("/synthetic/config"),
            Some("/synthetic/home"),
            Some("unix:path=/synthetic/bus"),
        ))
        .expect("valid synthetic environment");
        assert_eq!(saved.config_home, PathBuf::from("/synthetic/config"));
        assert_eq!(
            saved.config_file,
            PathBuf::from("/synthetic/config/Nextcloud/NextcloudTalkQtNative.conf")
        );
        assert_eq!(saved.bus_address, "unix:path=/synthetic/bus");
    }

    #[test]
    fn relative_or_empty_xdg_falls_back_to_absolute_home() {
        for xdg in [None, Some(""), Some("relative/config")] {
            let saved = resolve_saved_environment(&environment(xdg, Some("/synthetic/home"), None))
                .expect("absolute home fallback");
            assert_eq!(saved.config_home, PathBuf::from("/synthetic/home/.config"));
            assert_eq!(
                saved.config_file,
                PathBuf::from("/synthetic/home/.config/Nextcloud/NextcloudTalkQtNative.conf")
            );
            assert_eq!(saved.bus_address, "");
        }
    }

    #[test]
    fn missing_relative_and_invalid_paths_fail_pure_resolution() {
        assert_eq!(
            resolve_saved_environment(&environment(None, None, Some("unix:path=/synthetic/bus")))
                .unwrap_err(),
            LaunchPathError::MissingHome
        );
        assert_eq!(
            resolve_saved_environment(&environment(None, Some(""), None)).unwrap_err(),
            LaunchPathError::MissingHome
        );
        assert_eq!(
            resolve_saved_environment(&environment(Some("relative"), Some("relative-home"), None))
                .unwrap_err(),
            LaunchPathError::RelativeHome
        );
        assert_eq!(
            resolve_saved_environment(&environment(
                Some("/synthetic/\0config"),
                Some("/synthetic/home"),
                None
            ))
            .unwrap_err(),
            LaunchPathError::InvalidPath
        );
        assert_eq!(
            resolve_saved_environment(&environment(None, Some("/synthetic/\0home"), None))
                .unwrap_err(),
            LaunchPathError::InvalidPath
        );
    }

    #[test]
    fn explicit_bus_is_preserved_and_absent_bus_is_empty() {
        let explicit = resolve_saved_environment(&environment(
            Some("/synthetic/config"),
            None,
            Some("unix:path=/synthetic/no-bus"),
        ))
        .expect("valid synthetic environment");
        assert_eq!(explicit.bus_address, "unix:path=/synthetic/no-bus");

        let missing =
            resolve_saved_environment(&environment(Some("/synthetic/config"), None, None))
                .expect("valid synthetic environment");
        assert_eq!(missing.bus_address, "");
    }

    #[test]
    fn non_utf8_bus_address_becomes_empty_without_autolaunch() {
        let env = HostEnvironment::new(
            Some(OsString::from("/synthetic/config")),
            None,
            Some(OsString::from_vec(vec![0xff])),
        );
        let saved = resolve_saved_environment(&env).expect("valid synthetic environment");
        assert_eq!(saved.bus_address, "");
    }
}
