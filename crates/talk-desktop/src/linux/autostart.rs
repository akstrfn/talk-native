//! Linux XDG autostart entry.
//!
//! The filename and single `--autostart` argument preserve existing entries.
//! Enabling writes through
//! the shared owner-only atomic private-file writer, so a symlink at the
//! entry path is replaced rather than its target truncated. Inspecting and
//! disabling never require a usable executable: production resolves
//! `/proc/self/exe` only when a write is actually requested.

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::accounts::{StartupBackend, StartupError};
use crate::profile::private_file;

const AUTOSTART_DIRECTORY: &str = "autostart";
const ENTRY_NAME: &str = "nextcloud-talk-qt-native.desktop";
const EXEC_QUOTING_CHARACTERS: &[u8] = b" '\"\\><~|&;$*?#()`%";
const CURRENT_EXECUTABLE: &str = "/proc/self/exe";

#[derive(Debug)]
pub enum Error {
    InvalidConfigHome,
    InvalidExecutable,
    ExecutableUnavailable,
    Io(io::Error),
}

/// Linux XDG autostart entry under an already resolved absolute config home.
///
/// Production uses [`LinuxAutostart::new`] so the executable is resolved
/// lazily on a write. Tests inject an explicit path with
/// [`LinuxAutostart::with_executable`]; inspecting and disabling do not probe
/// or require that path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxAutostart {
    config_home: PathBuf,
    executable: Option<PathBuf>,
}

impl LinuxAutostart {
    /// Production entry owner; resolves the current executable only when an
    /// enable or rewrite is applied.
    pub fn new(config_home: impl Into<PathBuf>) -> Self {
        Self {
            config_home: config_home.into(),
            executable: None,
        }
    }

    /// Explicit executable path for isolated tests and callers that already
    /// resolved it. No host executable probing is performed.
    pub fn with_executable(
        config_home: impl Into<PathBuf>,
        executable: impl Into<PathBuf>,
    ) -> Self {
        Self {
            config_home: config_home.into(),
            executable: Some(executable.into()),
        }
    }

    pub fn entry_path(&self) -> PathBuf {
        self.config_home.join(AUTOSTART_DIRECTORY).join(ENTRY_NAME)
    }

    fn validate_config_home(&self) -> Result<(), Error> {
        let bytes = self.config_home.as_os_str().as_bytes();
        if bytes.is_empty() || bytes.contains(&0) || !self.config_home.is_absolute() {
            return Err(Error::InvalidConfigHome);
        }
        Ok(())
    }

    fn resolved_executable(&self) -> Result<PathBuf, Error> {
        match &self.executable {
            Some(executable) => Ok(executable.clone()),
            None => current_executable(),
        }
    }

    /// Inspect the entry path without parsing it. Only an existing regular
    /// file (including a legacy entry or a symlink to one) counts as enabled;
    /// a missing or non-regular entry is `Ok(false)`, while invalid paths and
    /// genuine I/O failures are errors.
    pub fn enabled(&self) -> Result<bool, Error> {
        self.validate_config_home()?;
        match fs::metadata(self.entry_path()) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::Io(error)),
        }
    }

    /// Atomically write the historical entry or unlink it. Disabling is a
    /// successful no-op when the entry is already missing and fails if a
    /// non-file (for example a directory) is present. The previous entry is
    /// left untouched on any failure.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), Error> {
        self.validate_config_home()?;
        let entry_path = self.entry_path();
        if !enabled {
            return match fs::remove_file(&entry_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(Error::Io(error)),
            };
        }
        let executable = self.resolved_executable()?;
        let contents = desktop_entry_contents(&executable)?;
        private_file::write_private_file(&entry_path, contents.as_bytes()).map_err(Error::Io)
    }
}

impl StartupBackend for LinuxAutostart {
    fn enabled(&mut self) -> Result<bool, StartupError> {
        LinuxAutostart::enabled(self).map_err(|_| StartupError)
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), StartupError> {
        LinuxAutostart::set_enabled(self, enabled).map_err(|_| StartupError)
    }
}

fn current_executable() -> Result<PathBuf, Error> {
    let path = fs::read_link(CURRENT_EXECUTABLE).map_err(|_| Error::ExecutableUnavailable)?;
    startup_executable(
        path,
        std::env::var_os("APPDIR").as_deref().map(Path::new),
        std::env::var_os("APPIMAGE").map(PathBuf::from),
    )
}

fn startup_executable(
    path: PathBuf,
    app_dir: Option<&Path>,
    image: Option<PathBuf>,
) -> Result<PathBuf, Error> {
    // The AppImage mount disappears on exit. Ignore variables inherited from
    // another AppImage unless this executable really runs from our AppDir.
    let path = if app_dir
        .is_some_and(|dir| dir.is_absolute() && path == dir.join("usr/bin/nextcloud-talk-native"))
    {
        image.ok_or(Error::ExecutableUnavailable)?
    } else {
        path
    };
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) || !path.is_absolute() {
        return Err(Error::ExecutableUnavailable);
    }
    let metadata = fs::metadata(&path).map_err(|_| Error::ExecutableUnavailable)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(Error::ExecutableUnavailable);
    }
    Ok(path)
}

/// Complete desktop entry contents for one absolute executable path.
pub fn desktop_entry_contents(executable: &Path) -> Result<String, Error> {
    let bytes = executable.as_os_str().as_bytes();
    if bytes.is_empty() || !executable.is_absolute() {
        return Err(Error::InvalidExecutable);
    }
    let escaped = escaped_exec_argument(bytes)?;
    Ok(format!(
        "[Desktop Entry]\nType=Application\nVersion=1.0\n\
         Name=Talk Native\nIcon={}\nExec={escaped} --autostart\n\
         X-GNOME-Autostart-enabled=true\nTerminal=false\n",
        crate::host::APP_ID
    ))
}

/// Escape one Exec argument per the freedesktop Desktop Entry specification.
///
/// Control characters (C0, DEL and C1), invalid UTF-8 and `=` are rejected.
/// Key-file string unescaping happens before Exec quoting, so quote, backtick,
/// dollar and backslash are escaped at both levels and `%` is doubled.
pub fn escaped_exec_argument(argument: &[u8]) -> Result<String, Error> {
    if argument.is_empty() {
        return Err(Error::InvalidExecutable);
    }
    let text = std::str::from_utf8(argument).map_err(|_| Error::InvalidExecutable)?;
    for character in text.chars() {
        let code = character as u32;
        if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) || character == '=' {
            return Err(Error::InvalidExecutable);
        }
    }
    let quoted = argument
        .iter()
        .any(|byte| EXEC_QUOTING_CHARACTERS.contains(byte));
    let mut escaped = String::with_capacity(argument.len() + usize::from(quoted) * 2);
    if quoted {
        escaped.push('"');
    }
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\\\\\"),
            '"' => escaped.push_str("\\\\\""),
            '`' => escaped.push_str("\\\\`"),
            '$' => escaped.push_str("\\\\$"),
            '%' => escaped.push_str("%%"),
            _ => escaped.push(character),
        }
    }
    if quoted {
        escaped.push('"');
    }
    Ok(escaped)
}

#[cfg(test)]
mod tests;
