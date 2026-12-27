use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;

#[cfg(unix)]
use rustix::fs::OFlags;

use super::{Entry, QUEUE};
use crate::launch::LaunchMode;

pub(super) static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(super) fn start(mode: LaunchMode) -> Option<Receiver<()>> {
    if !mode.uses_saved_profile() || std::env::var_os("TALK_LOG").as_deref() == Some("off".as_ref())
    {
        return None;
    }
    #[cfg(target_os = "linux")]
    let absolute = |key| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(target_os = "linux")]
    let dir = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|p| p.join(".local/state")))?
        .join("nextcloud-talk-slint");
    #[cfg(target_os = "android")]
    let dir = crate::android::directory()?.join("logs");
    #[cfg(windows)]
    let dir = crate::win::directory()?.join("logs");
    let (tx, rx) = sync_channel(128);
    let (done, finished) = sync_channel(1);
    thread::Builder::new()
        .name("talk-log".into())
        .spawn(move || {
            let _ = run(&dir, rx);
            ACTIVE.store(false, Ordering::Relaxed);
            let _ = done.send(());
        })
        .ok()?;
    *QUEUE.lock().unwrap() = Some(tx);
    super::write(|| {
        Some(format!(
            "start revision={} media=true autostart={}{}",
            super::revision(),
            mode.autostart(),
            if super::detail_build() {
                " diagnostics=detailed"
            } else {
                ""
            }
        ))
    });
    Some(finished)
}

#[cfg(unix)]
fn private(metadata: &fs::Metadata) -> io::Result<()> {
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(unix)]
fn open(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let metadata = file.metadata()?;
    private(&metadata)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(windows)]
fn open(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    crate::win::check_regular(&file)?;
    Ok(file)
}

#[cfg(unix)]
fn lock(dir: &Path) -> io::Result<File> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(dir)?;
    private(&lock.metadata()?)?;
    lock.try_lock()?;
    Ok(lock)
}

#[cfg(windows)]
fn lock(dir: &Path) -> io::Result<(File, File, File)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let parent = dir.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let root = crate::win::pin_directory(parent)?;
    fs::create_dir_all(dir)?;
    let logs = crate::win::pin_directory(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir.join("log.lock"))?;
    Ok((root, logs, lock))
}

fn run(dir: &Path, rx: Receiver<Entry>) -> io::Result<()> {
    let limit = if super::detail_build() {
        4 * 1024 * 1024
    } else {
        512 * 1024
    };
    let _lock = lock(dir)?;
    let path = dir.join("desktop.log");
    let mut file = open(&path)?;
    let mut size = file.metadata()?.len();
    ACTIVE.store(true, Ordering::Relaxed);
    for (time, message) in rx {
        let line = format!("{} {message}\n", time.format("%FT%T%.3fZ"));
        if size + line.len() as u64 > limit {
            fs::rename(&path, dir.join("desktop.log.1"))?;
            file = open(&path)?;
            size = 0;
        }
        file.write_all(line.as_bytes())?;
        size += line.len() as u64;
    }
    Ok(())
}
