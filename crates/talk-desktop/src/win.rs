//! Windows account and desktop integration. Only saved launches resolve a
//! per-user directory. Credentials and startup operations run on the owner.
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr::null_mut;

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, ERROR_SUCCESS, GetLastError},
    Security::Credentials::*,
    System::{Com::CoTaskMemFree, Registry::*},
    UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath},
};
use windows_sys::core::{PCWSTR, w};

use crate::accounts::{ProfileSource, StartupBackend, StartupError};
use crate::host::HostError;
use crate::profile::{CredentialBackend, CredentialError, CredentialWrite, SettingsStore};

pub(crate) fn directory() -> Option<PathBuf> {
    let mut raw = null_mut();
    // SAFETY: the shell returns a NUL-terminated, COM-allocated path. Copy it
    // while the allocation is live and free the allocation exactly once.
    unsafe {
        let result = SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_DONT_VERIFY as u32,
            null_mut(),
            &mut raw,
        );
        if raw.is_null() {
            return None;
        }
        let path = (result >= 0).then(|| {
            let len = windows_sys::Win32::Globalization::lstrlenW(raw) as usize;
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(raw, len)))
        });
        CoTaskMemFree(raw.cast());
        path.filter(|p| p.is_absolute())
            .map(|p| p.join("NextcloudTalkNative"))
    }
}

pub(crate) fn profile() -> Result<ProfileSource, HostError> {
    let root = directory().ok_or(HostError::Configuration(
        "Local application data unavailable.",
    ))?;
    Ok(ProfileSource::saved_with_startup(
        SettingsStore::new(root.join("profile.conf")),
        || Box::new(Credentials),
        Startup,
    ))
}

struct Credentials;

fn target(id: &str) -> Result<Vec<u16>, CredentialError> {
    if !crate::profile::valid_credential_id(id) {
        return Err(CredentialError::Invalid);
    }
    // Credential Manager compares targets without regard to case. Preserve
    // case-sensitive account identities by encoding the bytes first.
    use std::fmt::Write as _;
    let mut name = String::from("NextcloudTalkNative/");
    for byte in id.bytes() {
        write!(name, "{byte:02x}").unwrap();
    }
    Ok(format!("{name}\0").encode_utf16().collect())
}

impl CredentialBackend for Credentials {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        let target = target(id)?;
        let mut item = null_mut();
        // SAFETY: target is terminated. CredRead owns the whole returned
        // object including the counted blob until CredFree.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut item) == 0 {
                return if GetLastError() == ERROR_NOT_FOUND {
                    Ok(String::new())
                } else {
                    Err(CredentialError::Unavailable)
                };
            }
            let cred = &*item;
            let result = if cred.CredentialBlob.is_null()
                || !(1..=CRED_MAX_CREDENTIAL_BLOB_SIZE).contains(&cred.CredentialBlobSize)
            {
                Err(CredentialError::Invalid)
            } else {
                let blob = std::slice::from_raw_parts(
                    cred.CredentialBlob,
                    cred.CredentialBlobSize as usize,
                );
                String::from_utf8(blob.to_vec()).map_err(|_| CredentialError::Invalid)
            };
            CredFree(item.cast());
            result
        }
    }

    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        let mut target = target(id)?;
        if value.is_empty() || value.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(CredentialError::Invalid);
        }
        if mode == CredentialWrite::CreateOnly && !self.read(id)?.is_empty() {
            return Err(CredentialError::Conflict);
        }
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: value.len() as u32,
            CredentialBlob: value.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: all input buffers remain valid for the synchronous write.
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            return Err(CredentialError::Unavailable);
        }
        Ok(())
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        let target = target(id)?;
        // SAFETY: the input is a live NUL-terminated UTF-16 target name.
        if unsafe {
            CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) == 0
                && GetLastError() != ERROR_NOT_FOUND
        } {
            return Err(CredentialError::Unavailable);
        }
        Ok(())
    }
}

struct Startup;

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: PCWSTR = w!("NextcloudTalkNative");

fn command() -> Result<Vec<u16>, StartupError> {
    let exe = std::env::current_exe().map_err(|_| StartupError)?;
    let value: Vec<_> = "\""
        .encode_utf16()
        .chain(exe.as_os_str().encode_wide())
        .chain("\" --autostart\0".encode_utf16())
        .collect();
    if value.len() > 260 {
        return Err(StartupError);
    }
    Ok(value)
}

impl StartupBackend for Startup {
    fn enabled(&mut self) -> Result<bool, StartupError> {
        let mut value = [0u16; 260];
        let mut size = size_of_val(&value) as u32;
        // SAFETY: both names are static terminated strings and size bounds
        // the writable byte range. Never replace another command.
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                RUN,
                NAME,
                RRF_RT_REG_SZ,
                null_mut(),
                value.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match result {
            ERROR_FILE_NOT_FOUND => Ok(false),
            ERROR_SUCCESS if value[..size as usize / 2] == command()? => Ok(true),
            _ => Err(StartupError),
        }
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), StartupError> {
        if self.enabled()? == enabled {
            return Ok(());
        }
        // SAFETY: names and command are NUL-terminated. The buffer remains
        // alive through the synchronous registry call.
        let status = unsafe {
            if enabled {
                let value = command()?;
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    RUN,
                    NAME,
                    REG_SZ,
                    value.as_ptr().cast(),
                    size_of_val(value.as_slice()) as u32,
                )
            } else {
                RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME)
            }
        };
        if status != ERROR_SUCCESS || self.enabled()? != enabled {
            return Err(StartupError);
        }
        Ok(())
    }
}

use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::*;

pub(crate) fn pin_directory(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

pub(crate) fn check_regular(file: &File) -> io::Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the File owns the live handle and info is writable.
    if unsafe {
        GetFileType(file.as_raw_handle()) != FILE_TYPE_DISK
            || GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0
    } || info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || info.nNumberOfLinks != 1
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

pub(crate) async fn choose_file() -> Result<Option<crate::attachments::AttachmentPath>, ()> {
    use windows_sys::Win32::UI::Controls::Dialogs::*;
    tokio::task::spawn_blocking(|| {
        let mut path = vec![0u16; 4096];
        let mut picker = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            lpstrFile: path.as_mut_ptr(),
            nMaxFile: path.len() as u32,
            lpstrTitle: w!("Choose a file to send"),
            Flags: OFN_DONTADDTORECENT
                | OFN_NOCHANGEDIR
                | OFN_FILEMUSTEXIST
                | OFN_PATHMUSTEXIST
                | OFN_NODEREFERENCELINKS
                | OFN_EXPLORER
                | OFN_HIDEREADONLY,
            ..Default::default()
        };
        // SAFETY: the dialog is synchronous and the path buffer is pinned
        // for its lifetime. Multi-select is deliberately disabled.
        if unsafe { GetOpenFileNameW(&mut picker) } == 0 {
            return if unsafe { CommDlgExtendedError() } == 0 {
                Ok(None)
            } else {
                Err(())
            };
        }
        let end = path.iter().position(|c| *c == 0).ok_or(())?;
        let path = PathBuf::from(OsString::from_wide(&path[..end]));
        crate::attachments::AttachmentPath::new(path)
            .map(Some)
            .map_err(|_| ())
    })
    .await
    .map_err(|_| ())?
}

// Some Windows layouts under Wine map an ordinary letter to a function
// or media key in winit's layout cache. WM_CHAR still carries the correct
// composed text. Preserve the matching release and leave real hotkeys alone.
pub(crate) fn text_keys()
-> impl FnMut(&slint::Window, &slint::winit_030::winit::event::WindowEvent) -> bool {
    use slint::platform::WindowEvent as SlintEvent;
    use slint::winit_030::winit::{event::WindowEvent, keyboard::Key};
    let mut pressed = std::collections::HashMap::new();
    move |window, event| {
        if matches!(event, WindowEvent::Focused(false)) {
            pressed.clear();
        }
        let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = event
        else {
            return false;
        };
        let translated = if event.state.is_pressed() {
            if !matches!(event.logical_key, Key::Named(_)) {
                return false;
            }
            let Some(text) = event
                .text
                .as_deref()
                .filter(|s| !s.is_empty() && s.chars().all(char::is_alphanumeric))
            else {
                return false;
            };
            let text = slint::SharedString::from(text);
            pressed.insert(event.physical_key, text.clone());
            if event.repeat {
                SlintEvent::KeyPressRepeated { text }
            } else {
                SlintEvent::KeyPressed { text }
            }
        } else if let Some(text) = pressed.remove(&event.physical_key) {
            SlintEvent::KeyReleased { text }
        } else {
            return false;
        };
        window.dispatch_event(translated);
        true
    }
}

pub(crate) struct Cast;

impl Cast {
    pub(crate) fn single_display(&self) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CMONITORS};
        // SAFETY: this query accepts no pointers and returns a display count.
        unsafe { GetSystemMetrics(SM_CMONITORS) == 1 }
    }
}

pub(crate) async fn choose_screen() -> Result<Option<Cast>, ()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    tokio::task::spawn_blocking(|| {
        // SAFETY: static, terminated strings. The user must explicitly
        // approve the entire primary screen. Cancel is the default.
        let result = unsafe { MessageBoxW(null_mut(),
            w!("Share your entire primary screen with everyone in the call?\nOther apps and notifications will also be visible."),
            w!("Talk Native · Share screen"), MB_OKCANCEL | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND) };
        match result {
            IDOK => Ok(Some(Cast)),
            IDCANCEL => Ok(None),
            _ => Err(()),
        }
    }).await.map_err(|_|())?
}

pub(crate) fn prepare() -> Result<(), HostError> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    // SAFETY: ntdll is loaded for the life of this process. Query the
    // Wine export by name without loading a DLL or invoking the address.
    let wine = unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll"));
        if ntdll.is_null() {
            return Err(HostError::Configuration("Windows runtime unavailable."));
        }
        GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
    };
    if wine {
        talk_api::client::require_explicit_windows_roots();
    }

    let unavailable = HostError::Configuration("Incomplete Windows media installation.");
    let mut dir = std::env::current_exe().map_err(|_| unavailable)?;
    dir.pop();
    let scanner = dir.join("gst-plugin-scanner.exe");
    let Some(parent) = dir.parent() else {
        return Ok(());
    };
    let plugins = parent.join("lib/gstreamer-1.0");
    if !scanner.exists() && !plugins.exists() && !dir.ends_with("bin") {
        // An unbundled Cargo build uses its development SDK.
        return Ok(());
    }
    if !scanner.is_file() || !plugins.is_dir() {
        return Err(HostError::Configuration(
            "Incomplete Windows media installation.",
        ));
    }
    // SAFETY: these are Windows process environment operations performed
    // before starting Talk's threads or initializing any GStreamer APIs.
    unsafe {
        std::env::set_var("GST_PLUGIN_SCANNER_1_0", scanner);
        std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", plugins);
        std::env::set_var("GST_PLUGIN_PATH_1_0", "");
        std::env::remove_var("GST_PLUGIN_PATH");
    }
    Ok(())
}

// Slint 1.19.1 registers one top-level notification window per tray item,
// with icon ID 1. It exposes no notification or registration-result API.
// Only target this process's own icon. If the backend changes, fail open to
// a visible main window and never fall back to another application's icon.
fn tray_command(message: Option<(&str, &str)>) -> bool {
    use windows_sys::Win32::UI::{
        Shell::{
            NIF_INFO, NIIF_INFO, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIM_MODIFY,
            NOTIFYICONDATAW, Shell_NotifyIconW,
        },
        WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId},
    };
    let mut window = null_mut();
    // SAFETY: class is static. No window pointer is dereferenced or kept
    // beyond this command. Every candidate must belong to this process.
    unsafe {
        loop {
            window = FindWindowExW(
                null_mut(),
                window,
                w!("SlintSystemTrayWindow"),
                std::ptr::null(),
            );
            if window.is_null() {
                return false;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            if pid == std::process::id() {
                break;
            }
        }
    }
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    };
    if let Some((title, body)) = message {
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        balloon_text(&mut data.szInfoTitle, title);
        balloon_text(&mut data.szInfo, body);
    }
    // SAFETY: every fixed buffer is terminated, and the struct lives
    // through this synchronous shell call. No flags is a harmless probe.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
}

fn balloon_text(mut dst: &mut [u16], text: &str) {
    for ch in text.chars().filter(|c| !c.is_control()) {
        if dst.len() <= ch.len_utf16() {
            break;
        }
        let n = ch.encode_utf16(dst).len();
        dst = &mut dst[n..];
    }
    dst[0] = 0;
}

pub(crate) fn tray_available() -> bool {
    tray_command(None)
}

pub(crate) fn notify(title: &str, body: &str) {
    tray_command(Some((title, body)));
}

#[test]
fn credential_names_distinguish_case_sensitive_ids() {
    let name = |id| {
        String::from_utf16(&target(id).unwrap())
            .unwrap()
            .to_lowercase()
    };
    assert_ne!(name("legacyA"), name("legacya"));
    assert!(target("../other").is_err());
}
