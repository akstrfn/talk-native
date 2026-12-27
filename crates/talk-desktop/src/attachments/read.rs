//! Cancellation-aware bounded attachment read.
//!
//! Path validation and confirmation do no filesystem I/O and confirm only the
//! path, not file bytes. The file is pinned upon this function's first open:
//! on Linux with `openat2(O_PATH | O_CLOEXEC)` and `RESOLVE_NO_SYMLINKS`,
//! validated as a regular file up to 16 MiB, then reopened through
//! `/proc/self/fd/<pin>` with `O_NONBLOCK | O_NOCTTY` so a FIFO, device or
//! symlink replacement can neither block nor redirect the read. Metadata, an
//! exact-length read and an extra-byte probe detect changes, short reads and
//! growth.

use std::fmt;

use super::path::AttachmentPath;

/// Maximum attachment size accepted for upload (16 MiB).
pub const MAX_ATTACHMENT_BYTES: u64 = 16 * 1024 * 1024;

/// Why a confirmed local file was not returned for upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    Cancelled,
    Unsupported,
    Io(std::io::ErrorKind),
    AllocationFailed,
    NotRegular,
    InvalidSize,
    TooLarge,
    Changed,
    ShortRead,
    ExtraRead,
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("attachment read cancelled"),
            Self::Unsupported => {
                formatter.write_str("attachment reads are not supported on this platform")
            }
            Self::Io(kind) => write!(formatter, "attachment read failed ({kind:?})"),
            Self::AllocationFailed => formatter.write_str("attachment buffer allocation failed"),
            Self::NotRegular => formatter.write_str("attachment is not a regular file"),
            Self::InvalidSize => formatter.write_str("attachment has an invalid size"),
            Self::TooLarge => formatter.write_str("attachment exceeds 16 MiB"),
            Self::Changed => formatter.write_str("attachment changed while being read"),
            Self::ShortRead => formatter.write_str("attachment ended before its recorded size"),
            Self::ExtraRead => formatter.write_str("attachment grew while being read"),
        }
    }
}

impl std::error::Error for ReadError {}

#[cfg(target_os = "linux")]
pub fn read_attachment<F>(path: &AttachmentPath, is_cancelled: F) -> Result<Vec<u8>, ReadError>
where
    F: Fn() -> bool,
{
    use std::os::fd::AsRawFd;

    use rustix::fs::{self, CWD, FileType, Mode, OFlags, ResolveFlags, Stat};
    use rustix::io::{self as rio, Errno};

    const READ_CHUNK: usize = 64 * 1024;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Snapshot {
        dev: u64,
        ino: u64,
        size: u64,
        mtime: i64,
        mtime_nsec: u64,
        ctime: i64,
        ctime_nsec: u64,
    }

    fn io_error(error: Errno) -> ReadError {
        ReadError::Io(error.kind())
    }

    fn is_regular(stat: &Stat) -> bool {
        FileType::from_raw_mode(stat.st_mode).is_file()
    }

    // Conversions keep the snapshot portable across Linux architectures and
    // libc backends where the fields may be narrower than 64 bits.
    #[allow(clippy::useless_conversion)]
    fn snapshot(stat: &Stat) -> Result<Snapshot, ReadError> {
        let size = u64::try_from(stat.st_size).map_err(|_| ReadError::InvalidSize)?;
        Ok(Snapshot {
            dev: u64::from(stat.st_dev),
            ino: u64::from(stat.st_ino),
            size,
            mtime: i64::from(stat.st_mtime),
            mtime_nsec: u64::from(stat.st_mtime_nsec),
            ctime: i64::from(stat.st_ctime),
            ctime_nsec: u64::from(stat.st_ctime_nsec),
        })
    }

    if is_cancelled() {
        return Err(ReadError::Cancelled);
    }

    let pinned = fs::openat2(
        CWD,
        path.as_path(),
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(io_error)?;
    let before_stat = fs::fstat(&pinned).map_err(io_error)?;
    if !is_regular(&before_stat) {
        return Err(ReadError::NotRegular);
    }
    let before = snapshot(&before_stat)?;
    if before.size > MAX_ATTACHMENT_BYTES {
        return Err(ReadError::TooLarge);
    }

    let proc_path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
    let file = fs::openat(
        CWD,
        proc_path.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map_err(io_error)?;
    let opened_stat = fs::fstat(&file).map_err(io_error)?;
    if !is_regular(&opened_stat) {
        return Err(ReadError::NotRegular);
    }
    if snapshot(&opened_stat)? != before {
        return Err(ReadError::Changed);
    }

    let size = usize::try_from(before.size).map_err(|_| ReadError::TooLarge)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| ReadError::AllocationFailed)?;
    bytes.resize(size, 0);

    let mut offset = 0;
    while offset < size {
        if is_cancelled() {
            return Err(ReadError::Cancelled);
        }
        let end = (offset + READ_CHUNK).min(size);
        match rio::read(&file, &mut bytes[offset..end]) {
            Ok(0) => return Err(ReadError::ShortRead),
            Ok(count) => offset += count,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(io_error(error)),
        }
    }

    let mut extra = [0u8; 1];
    loop {
        match rio::read(&file, &mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(ReadError::ExtraRead),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(io_error(error)),
        }
    }

    let after_stat = fs::fstat(&file).map_err(io_error)?;
    if !is_regular(&after_stat) || snapshot(&after_stat)? != before {
        return Err(ReadError::Changed);
    }
    if is_cancelled() {
        return Err(ReadError::Cancelled);
    }
    Ok(bytes)
}

#[cfg(windows)]
pub fn read_attachment<F: Fn() -> bool>(
    path: &AttachmentPath,
    is_cancelled: F,
) -> Result<Vec<u8>, ReadError> {
    use std::{
        fs::OpenOptions,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    };
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, GetDriveTypeW},
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };
    let io = |error: std::io::Error| ReadError::Io(error.kind());
    if is_cancelled() {
        return Err(ReadError::Cancelled);
    }
    // A drive letter can designate a mapped network share. Pin every local
    // ancestor without delete sharing before opening the next component.
    let parents: Vec<_> = path.as_path().ancestors().skip(1).collect();
    let root = parents.last().ok_or(ReadError::NotRegular)?;
    let drive: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: drive points to a terminated, validated drive root.
    if !matches!(
        unsafe { GetDriveTypeW(drive.as_ptr()) },
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK | DRIVE_CDROM
    ) {
        return Err(ReadError::NotRegular);
    }
    let mut pins = Vec::new();
    for dir in parents.into_iter().rev() {
        if is_cancelled() {
            return Err(ReadError::Cancelled);
        }
        pins.push(crate::win::pin_directory(dir).map_err(io)?);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.as_path())
        .map_err(io)?;
    crate::win::check_regular(&file).map_err(|_| ReadError::NotRegular)?;
    let before = file.metadata().map_err(io)?;
    let bytes = read_bounded(&mut file, Some(before.len()), is_cancelled)?;
    let after = file.metadata().map_err(io)?;
    if before.len() != after.len()
        || before.modified().map_err(io)? != after.modified().map_err(io)?
    {
        return Err(ReadError::Changed);
    }
    Ok(bytes)
}

#[cfg(any(windows, target_os = "android", test))]
pub(crate) fn read_bounded(
    mut file: impl std::io::Read,
    length: Option<u64>,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<u8>, ReadError> {
    if length.is_some_and(|n| n > MAX_ATTACHMENT_BYTES) {
        return Err(ReadError::TooLarge);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length.unwrap_or_default() as usize)
        .map_err(|_| ReadError::AllocationFailed)?;
    let mut block = [0; 32 * 1024];
    loop {
        if cancelled() {
            return Err(ReadError::Cancelled);
        }
        let count = match file.read(&mut block) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ReadError::Io(e.kind())),
        };
        let next = (bytes.len() + count) as u64;
        if next > MAX_ATTACHMENT_BYTES {
            return Err(ReadError::TooLarge);
        }
        if length.is_some_and(|n| next > n) {
            return Err(ReadError::ExtraRead);
        }
        bytes
            .try_reserve(count)
            .map_err(|_| ReadError::AllocationFailed)?;
        bytes.extend_from_slice(&block[..count]);
    }
    if cancelled() {
        return Err(ReadError::Cancelled);
    }
    if length.is_some_and(|n| bytes.len() as u64 != n) {
        return Err(ReadError::ShortRead);
    }
    Ok(bytes)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn read_attachment<F>(_path: &AttachmentPath, is_cancelled: F) -> Result<Vec<u8>, ReadError>
where
    F: Fn() -> bool,
{
    if is_cancelled() {
        Err(ReadError::Cancelled)
    } else {
        Err(ReadError::Unsupported)
    }
}
