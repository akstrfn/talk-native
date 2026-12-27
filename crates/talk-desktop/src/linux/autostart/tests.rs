use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..32 {
            let mut random = [0u8; 8];
            getrandom::fill(&mut random).expect("random suffix");
            let path = std::env::temp_dir().join(format!(
                "talk-autostart-{label}-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                u64::from_ne_bytes(random)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create private temp root: {error}"),
            }
        }
        panic!("could not create unique private temp root");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entry_path(config_home: &Path) -> PathBuf {
    config_home
        .join("autostart")
        .join("nextcloud-talk-qt-native.desktop")
}

fn expected_entry(executable: &Path) -> String {
    let mut contents = String::from(
        "[Desktop Entry]\nType=Application\nVersion=1.0\nName=Talk Native\nIcon=nextcloud-talk-slint\nExec=",
    );
    contents.push_str(executable.to_str().expect("synthetic executable"));
    contents.push_str(" --autostart\nX-GNOME-Autostart-enabled=true\nTerminal=false\n");
    contents
}

fn read_contents(path: &Path) -> String {
    fs::read_to_string(path).expect("read synthetic entry")
}

fn count_entries(directory: &Path) -> usize {
    fs::read_dir(directory)
        .expect("read synthetic directory")
        .count()
}

#[test]
fn autostart_uses_the_portable_image_only_for_its_mounted_executable() {
    let root = TempRoot::new("appimage");
    let mount = root.path().join(".mount_Talk");
    let mounted = mount.join("usr/bin/nextcloud-talk-native");
    let image = root.path().join("Talk Native.AppImage");
    let native = root.path().join("nextcloud-talk-native");
    for path in [&native, &image] {
        fs::write(path, b"test").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let resolve = |path, image| startup_executable(path, Some(&mount), image);
    let launcher = resolve(mounted.clone(), Some(image.clone())).unwrap();
    assert_eq!(launcher, image);
    assert!(
        desktop_entry_contents(&launcher)
            .unwrap()
            .contains(&format!("Exec=\"{}\" --autostart\n", image.display()))
    );
    assert_eq!(
        resolve(native.clone(), Some(image.clone())).unwrap(),
        native
    );
    for bad in [
        None,
        Some(PathBuf::from("relative.AppImage")),
        Some(mount.clone()),
    ] {
        assert!(resolve(mounted.clone(), bad).is_err());
    }
    fs::set_permissions(&image, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(resolve(mounted, Some(image)).is_err());
}

#[test]
fn historical_entry_and_exec_quoting() {
    let raw = "/opt/Nextcloud Tálk ☎/quote\"back\\slash$`tick%bin/nextcloud-talk";
    let quoted =
        "\"/opt/Nextcloud Tálk ☎/quote\\\\\"back\\\\\\\\slash\\\\$\\\\`tick%%bin/nextcloud-talk\"";
    assert_eq!(
        escaped_exec_argument(raw.as_bytes()).expect("quoted argument"),
        quoted
    );
    assert!(
        desktop_entry_contents(Path::new(raw))
            .expect("quoted contents")
            .contains(&format!("Exec={quoted} --autostart\n"))
    );
    assert_eq!(
        escaped_exec_argument(b"/opt/plain/nextcloud-talk").expect("plain"),
        "/opt/plain/nextcloud-talk"
    );
    assert_eq!(
        escaped_exec_argument(b"/tmp/100%").expect("percent"),
        "\"/tmp/100%%\""
    );
    let invalid: &[&[u8]] = &[
        b"",
        b"/tmp/line\nbreak",
        b"/tmp/c1\xc2\x80path",
        b"/tmp/invalid\xc3\x28utf8",
        b"/tmp/nul\0path",
        b"/tmp/equals=path",
    ];
    for argument in invalid {
        assert!(
            escaped_exec_argument(argument).is_err(),
            "invalid argument {argument:?}"
        );
    }
    assert!(escaped_exec_argument(b"/tmp/nbsp\xc2\xa0path").is_ok());
    assert!(desktop_entry_contents(Path::new("relative/binary")).is_err());

    let root = TempRoot::new("entry");
    let config_home = root.path().join("config");
    let executable = root.path().join("nextcloud-talk-slint");
    let autostart = LinuxAutostart::with_executable(&config_home, &executable);
    let entry = entry_path(&config_home);
    assert_eq!(autostart.entry_path(), entry);
    assert!(!autostart.enabled().expect("missing entry"));

    autostart.set_enabled(true).expect("enable");
    assert_eq!(read_contents(&entry), expected_entry(&executable));
    assert_eq!(
        fs::metadata(&entry)
            .expect("entry metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(autostart.enabled().expect("enabled"));
    assert_eq!(count_entries(entry.parent().expect("parent")), 1);

    autostart.set_enabled(true).expect("idempotent enable");
    assert_eq!(read_contents(&entry), expected_entry(&executable));
    assert_eq!(count_entries(entry.parent().expect("parent")), 1);
    autostart.set_enabled(false).expect("disable");
    assert!(!entry.exists());
    assert!(!autostart.enabled().expect("disabled"));
    autostart
        .set_enabled(false)
        .expect("missing disable succeeds");
}

#[test]
fn legacy_symlink_and_invalid_executable_behaviour() {
    let root = TempRoot::new("legacy");
    let config_home = root.path().join("config");
    let executable = root.path().join("nextcloud-talk-slint");
    let autostart = LinuxAutostart::with_executable(&config_home, &executable);
    let entry = entry_path(&config_home);

    fs::create_dir_all(entry.parent().expect("parent")).expect("legacy directory");
    fs::write(
        &entry,
        "[Desktop Entry]\nType=Application\nName=Nextcloud Talk Qt Native\nExec=/opt/old/nextcloud-talk-slint\n",
    )
    .expect("legacy entry");
    assert!(autostart.enabled().expect("legacy entry detected"));
    autostart.set_enabled(true).expect("legacy rewritten");
    assert_eq!(read_contents(&entry), expected_entry(&executable));

    let target = root.path().join("target.desktop");
    fs::write(&target, "sentinel target contents\n").expect("symlink target");
    fs::remove_file(&entry).expect("remove regular entry");
    symlink(&target, &entry).expect("symlink entry");
    assert!(autostart.enabled().expect("symlink enabled"));
    autostart.set_enabled(true).expect("symlink replaced");
    assert!(
        !fs::symlink_metadata(&entry)
            .expect("entry")
            .file_type()
            .is_symlink()
    );
    assert_eq!(read_contents(&entry), expected_entry(&executable));
    assert_eq!(read_contents(&target), "sentinel target contents\n");

    fs::remove_file(&entry).expect("remove replacement");
    symlink(&target, &entry).expect("symlink again");
    autostart.set_enabled(false).expect("symlink unlinked");
    assert!(fs::symlink_metadata(&entry).is_err());
    assert_eq!(read_contents(&target), "sentinel target contents\n");

    autostart.set_enabled(true).expect("restore entry");
    let previous = "previous desktop entry contents\n";
    fs::write(&entry, previous).expect("prior entry");
    for invalid in [
        PathBuf::new(),
        root.path().join("bad\npath"),
        root.path().join("bad=path"),
        root.path().join("bad\u{80}path"),
    ] {
        let failing = LinuxAutostart::with_executable(&config_home, &invalid);
        assert!(failing.set_enabled(true).is_err());
        assert_eq!(read_contents(&entry), previous);
        assert_eq!(count_entries(entry.parent().expect("parent")), 1);
    }
    let without_executable = LinuxAutostart::with_executable(&config_home, PathBuf::new());
    assert!(
        without_executable
            .enabled()
            .expect("inspect without executable")
    );
    without_executable
        .set_enabled(false)
        .expect("disable without executable");
    assert!(!entry.exists());
    assert!(without_executable.set_enabled(true).is_err());
}

#[test]
fn invalid_paths_directory_cleanup_and_io_errors() {
    let root = TempRoot::new("paths");
    let config_home = root.path().join("config");
    let executable = root.path().join("nextcloud-talk-slint");
    let relative_executable = LinuxAutostart::with_executable(&config_home, "relative/binary");
    assert!(relative_executable.set_enabled(true).is_err());
    assert!(!entry_path(&config_home).exists());

    let relative_config = LinuxAutostart::with_executable("relative-config", &executable);
    assert!(relative_config.enabled().is_err());
    assert!(relative_config.set_enabled(true).is_err());
    assert!(relative_config.set_enabled(false).is_err());
    let empty_config = LinuxAutostart::with_executable(PathBuf::new(), &executable);
    assert!(empty_config.enabled().is_err());
    assert!(empty_config.set_enabled(false).is_err());
    let mut nul_config = config_home.as_os_str().to_os_string().into_vec();
    nul_config.push(0);
    let nul_config = LinuxAutostart::with_executable(OsString::from_vec(nul_config), &executable);
    assert!(nul_config.enabled().is_err());
    assert!(nul_config.set_enabled(false).is_err());
    let control_executable =
        LinuxAutostart::with_executable(&config_home, root.path().join("bad\npath"));
    assert!(control_executable.set_enabled(true).is_err());
    assert!(!entry_path(&config_home).exists());

    let autostart = LinuxAutostart::with_executable(&config_home, &executable);
    let entry = entry_path(&config_home);
    fs::create_dir_all(&entry).expect("directory entry");
    fs::write(entry.join("sentinel"), "sentinel contents\n").expect("sentinel");
    assert!(!autostart.enabled().expect("directory is not regular"));
    assert!(autostart.set_enabled(true).is_err());
    assert!(autostart.set_enabled(false).is_err());
    assert!(entry.is_dir());
    assert_eq!(
        read_contents(&entry.join("sentinel")),
        "sentinel contents\n"
    );
    assert_eq!(count_entries(entry.parent().expect("parent")), 1);

    let missing = LinuxAutostart::with_executable(root.path().join("missing"), &executable);
    assert!(!missing.enabled().expect("missing entry"));
    let blocker = root.path().join("blocker");
    fs::write(&blocker, "not a directory\n").expect("blocking file");
    let broken = LinuxAutostart::with_executable(&blocker, &executable);
    assert!(broken.enabled().is_err());
    assert!(broken.set_enabled(true).is_err());
    assert!(broken.set_enabled(false).is_err());
    assert_eq!(read_contents(&blocker), "not a directory\n");
}
