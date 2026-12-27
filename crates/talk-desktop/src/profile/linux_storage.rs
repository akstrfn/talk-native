//! Unix settings storage: explicit-path reader and directory-flock updater.
//!
//! A cooperating writer locks the containing directory for the whole
//! snapshot/credential/write/read-back transaction without creating a persistent
//! lock file. Stale snapshots fail before any credential side effect; a file
//! that changed while the credential callback ran aborts and compensates.

use std::ffi::OsStr;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use rustix::fs::{self, FileType, Mode, OFlags};
use rustix::io::{self as rio, Errno};
use rustix::process;

use super::super::codec::{MAX_BYTES, MAX_LINES};
use super::super::model::{AccountChange, SettingsError};
use super::super::private_file;
use super::{transaction, valid_path};

fn read_file_at<P: rustix::path::Arg>(
    directory: BorrowedFd<'_>,
    name: P,
) -> Result<Vec<u8>, SettingsError> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let fd = match fs::openat(directory, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Vec::new()),
        Err(_) => return Err(SettingsError::Io),
    };
    let status = fs::fstat(&fd).map_err(|_| SettingsError::Io)?;
    if FileType::from_raw_mode(status.st_mode) != FileType::RegularFile
        || status.st_uid != process::getuid().as_raw()
    {
        return Err(SettingsError::Io);
    }
    let mut contents = Vec::new();
    let mut block = [0u8; 8192];
    loop {
        match rio::read(&fd, &mut block) {
            Err(Errno::INTR) => continue,
            Err(_) => return Err(SettingsError::Io),
            Ok(0) => {
                if contents.iter().filter(|&&byte| byte == b'\n').count() > MAX_LINES
                    || contents.contains(&0)
                {
                    return Err(SettingsError::Invalid);
                }
                return Ok(contents);
            }
            Ok(count) => {
                if contents.len().saturating_add(count) > MAX_BYTES {
                    return Err(SettingsError::Invalid);
                }
                contents.extend_from_slice(&block[..count]);
            }
        }
    }
}

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, SettingsError> {
    if !valid_path(path) {
        return Err(SettingsError::Invalid);
    }
    read_file_at(fs::CWD, path.as_os_str())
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
    let filename: &OsStr = path.file_name().ok_or(SettingsError::Invalid)?;
    let directory =
        private_file::LockedDirectory::open(parent).map_err(|error| match error.kind() {
            std::io::ErrorKind::WouldBlock => SettingsError::Conflict,
            _ => SettingsError::Io,
        })?;

    transaction(
        transform,
        change,
        || read_file_at(directory.as_fd(), filename),
        |output| private_file::write_private_file_at(directory.as_fd(), filename, output),
    )
}
