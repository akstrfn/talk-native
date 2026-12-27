//! Windows settings live in the user's LocalAppData. Hold the containing
//! directory open against replacement and serialize writers with a sibling
//! opened without sharing. The shared transaction handles credential rollback.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

use super::super::codec::{MAX_BYTES, MAX_LINES};
use super::{AccountChange, SettingsError, transaction, valid_path};

use crate::win::{check_regular, pin_directory};

fn read(path: &Path) -> Result<Vec<u8>, SettingsError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(SettingsError::Io),
    };
    check_regular(&file).map_err(|_| SettingsError::Io)?;
    let mut data = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| SettingsError::Io)?;
    if data.len() > MAX_BYTES
        || data.contains(&0)
        || data.iter().filter(|&&b| b == b'\n').count() > MAX_LINES
    {
        return Err(SettingsError::Invalid);
    }
    Ok(data)
}

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, SettingsError> {
    if !valid_path(path) {
        return Err(SettingsError::Invalid);
    }
    let _dir = match pin_directory(path.parent().ok_or(SettingsError::Invalid)?) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(SettingsError::Io),
    };
    read(path)
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let nonce = getrandom::u64().map_err(|_| io::ErrorKind::Other)?;
    let temp = path.with_file_name(format!(".talk-{nonce}.tmp"));
    let mut file = File::create_new(&temp)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    // Rename commits the replacement. We sync the file, but cannot promise
    // directory-entry durability on power loss. A post-rename error must not
    // cause the transaction to roll credentials back under the new profile.
    let result = result.and_then(|_| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub(crate) fn update_file<F>(
    path: &Path,
    transform: F,
    change: Option<&mut dyn AccountChange>,
) -> Result<(), SettingsError>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, SettingsError>,
{
    if !valid_path(path) {
        return Err(SettingsError::Invalid);
    }
    let parent = path.parent().ok_or(SettingsError::Invalid)?;
    fs::create_dir_all(parent).map_err(|_| SettingsError::Io)?;
    let _dir = pin_directory(parent).map_err(|_| SettingsError::Io)?;
    let _lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(parent.join("profile.lock"))
        .map_err(|e| {
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                SettingsError::Conflict
            } else {
                SettingsError::Io
            }
        })?;
    transaction(
        transform,
        change,
        || read(path),
        |bytes| replace(path, bytes),
    )
}
