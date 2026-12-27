//! Safe private-file replacement for explicit Unix paths.
//!
//! Contents are written to a mode-0600 `O_EXCL` sibling, synced, then renamed
//! over the target. The temporary file is never left behind on failure.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags};
use rustix::io::Errno;

const PRIVATE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

fn invalid_input() -> io::Error {
    io::Error::from(Errno::INVAL)
}

fn valid_target_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && !bytes.contains(&0)
        && !bytes.contains(&b'/')
        && bytes != b"."
        && bytes != b".."
}

/// Atomically install `contents` as `name` inside an already opened directory.
///
/// `name` must be a single ordinary file name. A random private sibling is
/// created exclusively, adjusted to 0600, fully written, synced and renamed.
pub fn write_private_file_at(
    directory: BorrowedFd<'_>,
    name: &OsStr,
    contents: &[u8],
) -> io::Result<()> {
    if !valid_target_name(name) {
        return Err(invalid_input());
    }
    let mut nonce_bytes = [0u8; 8];
    getrandom::fill(&mut nonce_bytes).map_err(|_| io::Error::from(Errno::IO))?;
    let nonce = u64::from_ne_bytes(nonce_bytes);
    let temporary = format!(".talk-{nonce}.tmp");

    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    let fd =
        fs::openat(directory, temporary.as_str(), flags, PRIVATE_MODE).map_err(io::Error::from)?;

    let result = write_and_rename(directory, fd, &temporary, name, contents);

    if let Err(error) = result {
        let _ = fs::unlinkat(directory, temporary.as_str(), AtFlags::empty());
        return Err(error);
    }
    Ok(())
}

#[allow(unsafe_code)]
fn write_and_rename(
    directory: BorrowedFd<'_>,
    fd: OwnedFd,
    temporary: &str,
    name: &OsStr,
    contents: &[u8],
) -> io::Result<()> {
    let mut file = File::from(fd);
    fs::fchmod(&file, PRIVATE_MODE).map_err(io::Error::from)?;
    file.write_all(contents)?;
    fs::fsync(&file).map_err(io::Error::from)?;
    let raw_fd = file.into_raw_fd();
    // SAFETY: `file` exclusively owned `raw_fd`; `into_raw_fd` relinquished
    // ownership without closing. `try_close` is called exactly once here, is
    // never retried, and any failure propagates before rename so the temporary
    // file is unlinked. This is the only way to observe close(2) errors without
    // dropping them in `OwnedFd::drop`.
    unsafe { rustix::io::try_close(raw_fd) }.map_err(io::Error::from)?;
    fs::renameat(directory, temporary, directory, name).map_err(io::Error::from)?;
    // Rename commits the replacement. Flush its directory entry where supported.
    // Reporting a later error would roll credentials back under the new profile.
    let _ = fs::fsync(directory);
    Ok(())
}

/// Create missing directory components with mode 0700 recursively without
/// changing permissions on existing parents.
fn open_private_dir(path: &Path) -> io::Result<OwnedFd> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(fs::openat(
        fs::CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// Nonblocking writer lock held for one profile transaction.
pub(super) struct LockedDirectory(OwnedFd);

impl LockedDirectory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let directory = open_private_dir(path)?;
        fs::flock(&directory, FlockOperation::NonBlockingLockExclusive)?;
        Ok(Self(directory))
    }
}

impl AsFd for LockedDirectory {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Drop for LockedDirectory {
    fn drop(&mut self) {
        // A child between fork and exec can still hold a duplicate. Closing
        // our descriptor alone would leave the next transaction locked out.
        let _ = fs::flock(&self.0, FlockOperation::Unlock);
    }
}

/// Create private parent directories and atomically replace one explicit
/// absolute file.
pub fn write_private_file(target: &Path, contents: &[u8]) -> io::Result<()> {
    if !super::storage::valid_path(target) {
        return Err(invalid_input());
    }
    let parent = target.parent().ok_or_else(invalid_input)?;
    let name = target.file_name().ok_or_else(invalid_input)?;
    let directory = open_private_dir(parent)?;
    write_private_file_at(directory.as_fd(), name, contents)
}
