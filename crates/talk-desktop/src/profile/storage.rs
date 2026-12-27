//! Platform storage selection. The model, codec and repository stay
//! cross-platform; this boundary selects the private-file backend.

use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "linux_storage.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows_storage.rs"]
mod imp;
#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
#[path = "portable_storage.rs"]
mod imp;

pub(crate) use imp::{read_file, update_file};

/// Explicit absolute profile path with a regular, non-empty final component.
///
/// Validation inspects the literal path bytes instead of relying on
/// `Path::file_name`, which normalizes trailing `.` / `..`. Reject NUL, empty
/// final components (including trailing separators), `.` and `..`.
pub(crate) fn valid_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() || bytes.contains(&0) || bytes.ends_with(b"/") {
            return false;
        }
        let final_component = match bytes.iter().rposition(|&byte| byte == b'/') {
            Some(index) => &bytes[index + 1..],
            None => bytes,
        };
        !matches!(final_component, b"" | b"." | b"..")
    }
    #[cfg(not(unix))]
    {
        let text = path.as_os_str().to_string_lossy();
        if text.contains('\0') || text.ends_with('/') || text.ends_with('\\') {
            return false;
        }
        let final_component = text.rsplit(['/', '\\']).next().unwrap_or("");
        !matches!(final_component, "" | "." | "..")
    }
}

#[cfg(any(target_os = "linux", target_os = "android", windows))]
use super::model::{AccountChange, SettingsError};

#[cfg(any(target_os = "linux", target_os = "android", windows))]
fn rollback_after(
    change: &mut Option<&mut dyn AccountChange>,
    error: SettingsError,
) -> SettingsError {
    if let Some(callback) = change.as_mut()
        && !callback.rollback()
    {
        return SettingsError::Rollback;
    }
    error
}

/// Caller holds its platform's writer lock across this entire operation.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
fn transaction(
    transform: impl FnOnce(&[u8]) -> Result<Vec<u8>, SettingsError>,
    mut change: Option<&mut dyn AccountChange>,
    read: impl Fn() -> Result<Vec<u8>, SettingsError>,
    write: impl FnOnce(&[u8]) -> std::io::Result<()>,
) -> Result<(), SettingsError> {
    let data = read()?;
    let output = transform(&data)?;

    let applied = match change.as_mut() {
        Some(callback) => callback.apply(),
        None => true,
    };
    if !applied {
        return Err(rollback_after(&mut change, SettingsError::Credentials));
    }

    // A non-cooperating writer must not be
    // silently overwritten after we spent time in the credential backend.
    match read() {
        Ok(current) if current == data => {}
        _ => return Err(rollback_after(&mut change, SettingsError::Conflict)),
    }

    if output != data && write(&output).is_err() {
        return Err(rollback_after(&mut change, SettingsError::Io));
    }
    Ok(())
}
