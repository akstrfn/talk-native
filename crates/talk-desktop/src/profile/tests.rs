use super::codec;
use super::*;

// ---------------------------------------------------------------------------
// Cross-platform codec / model / URL gate tests
// ---------------------------------------------------------------------------

#[test]
fn codec_quotes_decodes_and_rejects_unsupported_legacy_values() {
    assert_eq!(
        codec::quote("äBb", true),
        r#""@ByteArray(\xc3\xa4\x42\x62)""#
    );
    assert_eq!(
        codec::decode(codec::quote("äBb", true).as_bytes()).unwrap(),
        "äBb"
    );
    for value in [
        "@synthetic; \"quoted\" \\ test",
        " demo, 🦊 ",
        "@literal",
        "@ByteArray(fake)",
        "@Invalid()",
        "plain",
        "",
    ] {
        let encoded = codec::quote(value, false);
        assert_eq!(
            codec::decode(encoded.as_bytes()).unwrap(),
            value,
            "{encoded}"
        );
    }
    assert_eq!(codec::decode(b"\"@@literal\"").unwrap(), "@literal");
    assert_eq!(codec::decode(b"@Invalid()").unwrap(), "");
    assert_eq!(codec::decode(b"\"@@Invalid()\"").unwrap(), "@Invalid()");
    assert_eq!(codec::decode(b"@ByteArray([1])").unwrap(), "[1]");
    assert_eq!(codec::decode(b"\"@ByteArray([1])\"").unwrap(), "[1]");
    assert_eq!(codec::decode(b"value; comment").unwrap(), "value");
    assert_eq!(codec::legacy_string(b"@@literal").unwrap(), "@literal");
    assert_eq!(codec::legacy_string(b"").unwrap(), "");

    for bad in [
        b"\"unfinished".as_slice(),
        br#""bad\q""#,
        br#""\x""#,
        br#""\xd800""#,
        br#""a\x00 b""#,
        b"\"a\xffb\"",
        b"\"@ByteArray(\xff)\"",
    ] {
        assert!(codec::decode(bad).is_err(), "{bad:?}");
    }
    for bad in [
        b"@Variant(opaque)".as_slice(),
        b"first, second",
        br#""@Invalid()""#,
    ] {
        assert!(codec::legacy_string(bad).is_err(), "{bad:?}");
    }
    assert!(codec::valid_legacy_id("alice-1_A"));
    assert!(!codec::valid_legacy_id(""));
    assert!(!codec::valid_legacy_id("../alice"));
    assert!(!codec::valid_legacy_id("a b"));
    assert!(valid_credential_id(&"a".repeat(128)));
    assert_eq!(
        valid_credential_id(&"a".repeat(129)),
        !cfg!(any(windows, target_os = "android"))
    );
}

#[test]
fn account_server_gate_allows_cleartext_only_on_loopback() {
    for safe in [
        "https://example.invalid/cloud",
        "HTTPS://Example.COM/Path",
        "http://LOCALHOST:8080/cloud",
        "http://localhost/",
        "http://127.9.8.7/",
        "http://[::1]:8080/",
        "https://example.invalid:080/cloud",
        "https://example.invalid:65535/",
        "https://example.com./path",
        "https://_example.com/",
    ] {
        assert!(is_safe_account_server(safe), "{safe}");
    }
    for unsafe_url in [
        "",
        "relative/path",
        "http://example.invalid",
        "http://127.example.invalid",
        "http://[::2]",
        "https://example.invalid/?foo",
        "https://example.invalid/#foo",
        "ftp://example.invalid/",
        "https://userinfo@example.invalid",
        "https://user:pass@example.invalid/",
        "https://@example.invalid",
        "https://example.invalid:0/",
        "https://example.invalid:65536/",
        "https://example.invalid:/",
        "https://0177.0.0.1/",
        "https://127.0.0.1./",
        "https://example..com/",
        "https://-example.com/",
        "https://example-.com/",
        "https://exa%6dple.com/",
        "https://exa mple.com/",
        "https://example.invalid/%00",
        "https://example.invalid/%5C",
        "http://localhost./",
        "https://[::1]x/",
        "https://example.invalid//",
        "https://example.invalid//cloud",
        "https://example.invalid/cloud//",
        "https://example.invalid/a//b",
        "http:////example.com/",
        "https:/example.com/",
        "https://example.invalid/a/../b",
        "https://example.invalid/a/./b",
        "https://example.invalid/a/%2e%2e/b",
        "https://example.invalid/a/%2E./b",
        "https://example.invalid/cloud/%2e%2e",
        "https://example.invalid/a%2fb",
    ] {
        assert!(!is_safe_account_server(unsafe_url), "{unsafe_url}");
    }
}

#[test]
fn profile_resolution_keeps_stale_values_distinct() {
    let profile = DesktopProfile {
        app: AppSettings {
            last_active_account_id: "other".into(),
            ..AppSettings::default()
        },
        root_active_account_id: "old".into(),
        accounts: vec![],
    };
    assert_eq!(profile.active_account_id(true), "other");
    assert_eq!(profile.active_account_id(false), "old");
}

#[derive(Default)]
struct PersistentStub {
    writes: u32,
}

impl CredentialBackend for PersistentStub {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, _id: &str) -> Result<String, CredentialError> {
        Ok(String::new())
    }

    fn write(
        &mut self,
        _id: &str,
        _value: &str,
        _mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        self.writes += 1;
        Ok(())
    }

    fn erase(&mut self, _id: &str) -> Result<(), CredentialError> {
        Ok(())
    }
}

fn temporary_account() -> SavedAccount {
    SavedAccount {
        server_url: "https://example.invalid/cloud/".into(),
        login_name: "alice".into(),
        display_name: "Alice".into(),
        user_id: "user-a".into(),
        ..SavedAccount::default()
    }
}

#[test]
fn native_account_identifiers_retain_version_and_variant() {
    let id = new_account_id().unwrap();
    assert_eq!(id.len(), 36);
    assert_eq!(id.as_bytes()[14], b'4');
    assert!("89ab".contains(id.as_bytes()[19] as char));
    assert!(
        id.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || byte == b'-')
    );
    assert_ne!(new_account_id().unwrap(), id);
}

#[test]
fn profile_without_file_accepts_only_session_credentials() {
    let mut keyring = PersistentStub::default();
    assert_eq!(
        AccountRepository::open(None, &mut keyring).err(),
        Some(Error::Invalid)
    );
    let mut session = SessionCredentials::default();
    let repo = AccountRepository::open(None, &mut session).unwrap();
    assert!(repo.profile().accounts.is_empty());
    drop(repo);
    let mut session = SessionCredentials::default();
    let mut repo = AccountRepository::open(None, &mut session).unwrap();
    assert_eq!(repo.login(temporary_account(), "temporary"), Ok(()));
    assert_eq!(repo.active_credential().unwrap(), "temporary");
    let id = repo.profile().active_account_id(true).to_string();
    assert_eq!(repo.remove(&id), Ok(()));
    assert!(repo.profile().accounts.is_empty());
    assert_eq!(keyring.writes, 0);
}

#[cfg(target_os = "linux")]
mod linux_tests {
    use super::super::codec;
    use super::super::private_file;
    use super::super::{
        AccountChange, AccountRepository, Change, CredentialBackend, CredentialError,
        CredentialWrite, DesktopProfile, Error, LegacySource, SavedAccount, SessionCredentials,
        SettingsError, SettingsStore, is_safe_account_server, migrate_credential,
        normalized_account_server,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustix::fs::{self as rfs, FlockOperation, Mode, OFlags};
    use rustix::process;
    use serde_json::{Map, Value};

    const FIXTURE: &str = r#"[General]
activeAccountId=alice

[accounts]
list="@ByteArray([{\"id\":\"alice\",\"loginName\":\"alice\",\"displayName\":\"\xc3\xa4\x42\x62\",\"userId\":\"a\",\"serverUrl\":\"https://example.invalid\",\"talkCapabilities\":{\"spreed\":{\"features\":[\"chat\"]}}},{\"id\":\"bob\"}])"

[app]
lastActiveAccountId=bob
themeMode=2
highContrast=true
largeText=true
launchInBackground=1
monochromeTray=true
notificationPreviews=false
sendOnEnter=false
runOnStartup=true
closeToTray=0
playMessageSound=false
playCallSound=false
showNotifications=false
logLevel=3
zoomPercent=125
futureKey=@Variant(opaque)

[other]
; preserve this exact comment
foo=keep me

[credentials]
alice="@@synthetic; \"quoted\" \\ test"
[credentialStoreFallback]
bob=" demo, 🦊 "
"#;

    const LEGACY_BYTES: &str = r#"[accounts]
list="@ByteArray([{\"id\":\"a\",\"loginName\":\"alice\",\"serverUrl\":\"https://example.invalid/cloud\"}])"
[credentials]
a=old
[credentialStoreFallback]
a=previous
other=unrelated
"#;

    struct Fixture {
        root: PathBuf,
        file: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "talk-settings-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .expect("create synthetic fixture root");
            let file = root.join("NextcloudTalkQtNative.conf");
            Self { root, file }
        }

        fn write(&self, bytes: impl AsRef<[u8]>) {
            fs::write(&self.file, bytes).expect("write synthetic fixture");
            fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600))
                .expect("chmod synthetic fixture");
        }

        fn read(&self) -> Vec<u8> {
            fs::read(&self.file).unwrap_or_default()
        }

        fn read_string(&self) -> String {
            String::from_utf8(self.read()).expect("UTF-8 fixture")
        }

        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.root)
                .expect("read fixture root")
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn mode(&self) -> u32 {
            fs::metadata(&self.file).unwrap().permissions().mode() & 0o777
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn alice() -> SavedAccount {
        let mut capabilities = Map::new();
        capabilities.insert("version".into(), Value::from(4));
        SavedAccount {
            id: "untrusted".into(),
            server_url: " https://example.invalid/cloud/ ".into(),
            login_name: "alice".into(),
            display_name: "Alice".into(),
            user_id: "user-a".into(),
            talk_capabilities: capabilities,
        }
    }

    #[derive(Default)]
    struct KeyringState {
        storage: SessionCredentials,
        locked: bool,
        refuse_erase: bool,
        lose_reply: bool,
        attempted_id: String,
        rewrite_on_write: Option<(PathBuf, Vec<u8>)>,
        external_after_write: Option<String>,
        writes: u32,
    }

    impl KeyringState {
        fn read_item(&mut self, id: &str) -> Result<String, CredentialError> {
            if self.locked {
                return Err(CredentialError::Unavailable);
            }
            self.storage.read(id)
        }

        fn after_success(&mut self, id: &str) {
            if let Some((path, contents)) = self.rewrite_on_write.take() {
                let _ = fs::write(path, contents);
            }
            if let Some(external) = self.external_after_write.take() {
                let _ = self.storage.write(id, &external, CredentialWrite::Replace);
            }
        }

        fn write_item(
            &mut self,
            id: &str,
            value: &str,
            mode: CredentialWrite,
        ) -> Result<(), CredentialError> {
            self.writes += 1;
            self.attempted_id = id.to_string();
            let result = self.storage.write(id, value, mode);
            if result.is_ok() {
                self.after_success(id);
            }
            if std::mem::replace(&mut self.lose_reply, false) {
                return Err(CredentialError::Unavailable);
            }
            result
        }

        fn erase_item(&mut self, id: &str) -> Result<(), CredentialError> {
            if self.refuse_erase {
                return Err(CredentialError::Unavailable);
            }
            let result = self.storage.erase(id);
            if result.is_ok() {
                self.after_success(id);
            }
            if std::mem::replace(&mut self.lose_reply, false) {
                return Err(CredentialError::Unavailable);
            }
            result
        }
    }

    #[derive(Clone)]
    struct Keyring {
        inner: Rc<RefCell<KeyringState>>,
    }

    impl Keyring {
        fn new() -> Self {
            Self {
                inner: Rc::new(RefCell::new(KeyringState::default())),
            }
        }
        fn read(&self, id: &str) -> Result<String, CredentialError> {
            self.inner.borrow_mut().read_item(id)
        }
        fn writes(&self) -> u32 {
            self.inner.borrow().writes
        }
        fn attempted_id(&self) -> String {
            self.inner.borrow().attempted_id.clone()
        }
        fn set_locked(&self, value: bool) {
            self.inner.borrow_mut().locked = value;
        }
        fn set_refuse_erase(&self, value: bool) {
            self.inner.borrow_mut().refuse_erase = value;
        }
        fn set_lose_reply(&self, value: bool) {
            self.inner.borrow_mut().lose_reply = value;
        }
        fn rewrite_on_write(&self, path: PathBuf, contents: Vec<u8>) {
            self.inner.borrow_mut().rewrite_on_write = Some((path, contents));
        }
        fn external_after_write(&self, value: &str) {
            self.inner.borrow_mut().external_after_write = Some(value.to_string());
        }
    }

    impl CredentialBackend for Keyring {
        fn persistent(&self) -> bool {
            true
        }
        fn read(&mut self, id: &str) -> Result<String, CredentialError> {
            self.inner.borrow_mut().read_item(id)
        }
        fn write(
            &mut self,
            id: &str,
            value: &str,
            mode: CredentialWrite,
        ) -> Result<(), CredentialError> {
            self.inner.borrow_mut().write_item(id, value, mode)
        }
        fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
            self.inner.borrow_mut().erase_item(id)
        }
    }

    #[derive(Default)]
    struct MigrationKeyring {
        item: String,
        locked: bool,
        refuse: bool,
        bad_readback: bool,
        writes: u32,
        modes: Vec<CredentialWrite>,
        after_write: Option<Box<dyn FnMut()>>,
    }

    impl CredentialBackend for MigrationKeyring {
        fn persistent(&self) -> bool {
            true
        }
        fn read(&mut self, _id: &str) -> Result<String, CredentialError> {
            if self.locked {
                return Err(CredentialError::Unavailable);
            }
            if self.bad_readback && self.writes > 0 {
                return Ok("wrong".into());
            }
            Ok(self.item.clone())
        }
        fn write(
            &mut self,
            _id: &str,
            value: &str,
            mode: CredentialWrite,
        ) -> Result<(), CredentialError> {
            self.writes += 1;
            self.modes.push(mode);
            if self.refuse || !self.item.is_empty() {
                return Err(CredentialError::Unavailable);
            }
            self.item = value.to_string();
            if let Some(mut callback) = self.after_write.take() {
                callback();
            }
            Ok(())
        }
        fn erase(&mut self, _id: &str) -> Result<(), CredentialError> {
            panic!("migration must not delete existing keyring data");
        }
    }

    fn test_filter_name(name: &str) -> String {
        let full = format!("{}::{name}", module_path!());
        full.split_once("::")
            .map(|(_, rest)| rest.to_string())
            .unwrap_or(full)
    }

    fn decode_accounts_json(file: &Path) -> Vec<Value> {
        let data = fs::read(file).unwrap();
        let lines = codec::parse_lines(&data).unwrap();
        let value = lines
            .iter()
            .find(|line| line.group == b"accounts" && line.key == b"list")
            .expect("accounts list");
        let decoded = codec::decode(value.value).unwrap();
        let parsed: Value = serde_json::from_str(&decoded).unwrap();
        parsed.as_array().unwrap().clone()
    }

    #[test]
    fn desktop_settings_read_without_mutation_and_patch_only_changed_keys() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let store = SettingsStore::new(fixture.file.clone());
        let loaded = store.load().unwrap();
        let p = &loaded;
        assert_eq!(p.active_account_id(true), "bob");
        assert_eq!(p.active_account_id(false), "alice");
        assert_eq!(p.accounts.len(), 2);
        let alice = &p.accounts[0];
        assert_eq!(alice.display_name, "äBb");
        assert_eq!(
            alice.talk_capabilities["spreed"]["features"][0],
            Value::String("chat".into())
        );
        let a = &p.app;
        assert_eq!(a.theme_mode, 2);
        assert_eq!(a.log_level, 3);
        assert_eq!(a.zoom_percent, 125);
        assert!(a.high_contrast);
        assert!(a.large_text);
        assert!(a.launch_in_background);
        assert!(a.monochrome_tray);
        assert!(a.run_on_startup);
        assert!(!a.send_on_enter);
        assert!(!a.play_message_sound);
        assert!(!a.play_call_sound);
        assert!(!a.notification_previews);
        assert!(
            a.inline_images,
            "existing profiles default to inline images"
        );
        assert!(!a.show_notifications);
        assert!(!a.close_to_tray);
        assert_eq!(
            store
                .read_legacy("alice", LegacySource::Credentials)
                .unwrap(),
            "@synthetic; \"quoted\" \\ test"
        );
        assert_eq!(
            store.read_legacy("bob", LegacySource::Fallback).unwrap(),
            " demo, 🦊 "
        );
        assert_eq!(
            store.read_legacy("../alice", LegacySource::Fallback),
            Err(SettingsError::Invalid)
        );
        assert_eq!(store.save(p, p, None), Ok(()));
        assert_eq!(fixture.read_string(), FIXTURE);
        let mut next = p.clone();
        next.app.zoom_percent = 150;
        assert_eq!(store.save(p, &next, None), Ok(()));
        let mut expected = FIXTURE.to_string();
        let position = expected.find("125").unwrap();
        expected.replace_range(position..position + 3, "150");
        assert_eq!(fixture.read_string(), expected);
        assert_eq!(store.load().unwrap(), next);
        assert_eq!(fixture.mode(), 0o600);
        let mut newer = next.clone();
        newer.app.last_active_account_id = "alice".into();
        newer.app.inline_images = false;
        newer.accounts[1].display_name = "你好🦊B1; \"Hi\" \\ ☺".into();
        assert_eq!(store.save(&next, &newer, None), Ok(()));
        assert_eq!(store.load().unwrap(), newer);
        let text = fixture.read_string();
        assert!(text.contains("futureKey=@Variant(opaque)"));
        assert!(text.contains("; preserve this exact comment\nfoo=keep me"));
        assert_eq!(
            store.read_legacy("bob", LegacySource::Fallback).unwrap(),
            " demo, 🦊 "
        );
    }

    #[test]
    fn root_only_selection_never_overrides_desktop_fallback() {
        let fixture = Fixture::new();
        let data = "[General]\r\nactiveAccountId=b\r\n[accounts]\r\n".to_string()
            + r#"list="[{\"id\":\"a\",\"displayName\":\"Å\"},{\"id\":\"b\"}]""#;
        fixture.write(&data);
        let store = SettingsStore::new(fixture.file.clone());
        let p = store.load().unwrap();
        assert_eq!(p.active_account_id(true), "a");
        assert_eq!(p.active_account_id(false), "b");
        assert!(p.app.last_active_account_id.is_empty());
        assert_eq!(p.accounts[0].display_name, "Å");
        assert_eq!(fixture.read_string(), data);
        let mut next = p.clone();
        next.app.last_active_account_id = "b".into();
        assert_eq!(store.save(&p, &next, None), Ok(()));
        assert!(
            fixture
                .read_string()
                .starts_with(&format!("{data}\r\n[app]\r\n"))
        );
        assert_eq!(store.load().unwrap(), next);
    }

    #[test]
    fn settings_creation_stale_write_malformed_data_and_io_failures() {
        let fixture = Fixture::new();
        let store = SettingsStore::new(fixture.file.clone());
        let empty = DesktopProfile::default();
        assert_eq!(store.load().unwrap(), empty);
        assert_eq!(store.save(&empty, &empty, None), Ok(()));
        assert!(!fixture.file.exists());
        let mut first = DesktopProfile::default();
        first.app.zoom_percent = 150;
        first.app.last_active_account_id = "@id, test".into();
        first.accounts.push(SavedAccount {
            id: "id".into(),
            server_url: "https://example.invalid".into(),
            login_name: "a".into(),
            display_name: "Name".into(),
            user_id: "a".into(),
            talk_capabilities: Map::new(),
        });
        assert_eq!(store.save(&empty, &first, None), Ok(()));
        assert_eq!(store.load().unwrap(), first);
        let bytes = fixture.read();
        assert!(!String::from_utf8_lossy(&bytes).contains("credential"));
        assert_eq!(fixture.mode(), 0o600);
        let mut other = first.clone();
        other.app.send_on_enter = false;
        assert_eq!(
            store.save(&empty, &other, None),
            Err(SettingsError::Conflict)
        );

        let lock = fs::File::open(&fixture.root).unwrap();
        rfs::flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
        assert_eq!(
            store.save(&first, &other, None),
            Err(SettingsError::Conflict)
        );
        rfs::flock(&lock, FlockOperation::Unlock).unwrap();
        drop(lock);

        other.accounts.push(first.accounts[0].clone());
        assert_eq!(
            store.save(&first, &other, None),
            Err(SettingsError::Invalid)
        );
        assert_eq!(fixture.read(), bytes);

        for bad in [
            "[accounts]\nlist=not-json",
            "[accounts]\nlist=@ByteArray([{}])",
            "[app]\nthemeMode=\"unfinished",
            "[accounts]\nlist=@ByteArray([7])",
            "[accounts]\nlist=\"[{\\\"id\\\":\\\"a\\\"},{\\\"id\\\":\\\"../bad\\\"}]\"",
            "[app]\n[future\nzoomPercent=150",
            "[app] invalid",
            "[app]\nthemeMode=+1",
            "[app]\nzoomPercent=",
            "[accounts]\nlist=\"[{\\\"id\\\":\\\"a\\\",\\\"displayName\\\":7}]\"",
            "[accounts]\nlist=\"[{\\\"id\\\":\\\"a\\\",\\\"talkCapabilities\\\":[\\\"future\\\"]}]\"",
        ] {
            fixture.write(bad);
            assert!(store.load().is_err(), "{bad}");
            assert!(store.save(&empty, &first, None).is_err(), "{bad}");
            assert_eq!(fixture.read_string(), bad);
        }

        fixture.write(FIXTURE);
        let link = fixture.root.join("symlink");
        symlink(&fixture.file, &link).unwrap();
        assert!(SettingsStore::new(link.clone()).load().is_err());
        assert!(
            SettingsStore::new(link.clone())
                .save(&empty, &first, None)
                .is_err()
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            SettingsStore::new(fixture.file.join("child"))
                .save(&empty, &first, None)
                .is_err()
        );
        assert!(
            SettingsStore::new(PathBuf::from("relative.conf"))
                .load()
                .is_err()
        );
    }

    #[test]
    fn stale_ids_with_no_accounts_retain_their_distinct_qt_values() {
        let fixture = Fixture::new();
        fixture.write("[General]\nactiveAccountId=old\n[app]\nlastActiveAccountId=other\n");
        let loaded = SettingsStore::new(fixture.file.clone()).load().unwrap();
        assert_eq!(loaded.active_account_id(true), "other");
        assert_eq!(loaded.active_account_id(false), "old");
    }

    #[test]
    fn changing_a_duplicate_setting_replaces_every_copy() {
        let fixture = Fixture::new();
        fixture.write("[app]\nzoomPercent=120\nfuture=one\n[other]\nzoomPercent=90\n[app]\nzoomPercent=130\nfuture=two\n");
        let store = SettingsStore::new(fixture.file.clone());
        let before = store.load().unwrap();
        assert_eq!(before.app.zoom_percent, 130);
        let mut after = before.clone();
        after.app.zoom_percent = 140;
        store.save(&before, &after, None).unwrap();
        assert_eq!(store.load().unwrap(), after);
        assert_eq!(
            fixture.read_string(),
            "[app]\nzoomPercent=140\nfuture=one\n[other]\nzoomPercent=90\n[app]\nfuture=two\n"
        );
    }

    #[test]
    fn bom_crlf_and_unknown_lines_are_preserved() {
        let fixture = Fixture::new();
        let original =
            b"\xef\xbb\xbf[app]\r\nzoomPercent=120\r\nfuture=@Variant(x)\r\n[other]\r\nfoo=bar\r\n";
        fixture.write(original);
        let store = SettingsStore::new(fixture.file.clone());
        let before = store.load().unwrap();
        assert_eq!(before.app.zoom_percent, 120);
        let mut after = before.clone();
        after.app.zoom_percent = 140;
        assert_eq!(store.save(&before, &after, None), Ok(()));
        let bytes = fixture.read();
        assert!(bytes.starts_with(b"\xef\xbb\xbf"));
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("zoomPercent=140\r\n"));
        assert!(text.contains("future=@Variant(x)\r\n"));
        assert!(text.contains("[other]\r\nfoo=bar\r\n"));
    }

    #[test]
    fn unknown_account_extensions_are_preserved_per_account() {
        let fixture = Fixture::new();
        let data = r#"[accounts]
list="@ByteArray([{\"id\":\"a\",\"loginName\":\"alice\",\"serverUrl\":\"https://example.invalid\",\"futureAccount\":{\"keep\":[1,2]},\"talkCapabilities\":{\"spreed\":{\"future\":true}}},{\"id\":\"b\",\"loginName\":\"bob\",\"serverUrl\":\"https://example.invalid\",\"otherExtension\":\"keep-b\"}])"
"#;
        fixture.write(data);
        let store = SettingsStore::new(fixture.file.clone());
        let before = store.load().unwrap();
        let mut after = before.clone();
        after.accounts.reverse();
        after.accounts[0].display_name = "Bob".into();
        after.accounts[1].display_name = "Alice".into();
        assert_eq!(store.save(&before, &after, None), Ok(()));
        assert_eq!(store.load().unwrap(), after);
        let accounts = decode_accounts_json(&fixture.file);
        let a = accounts
            .iter()
            .find(|account| account["id"] == "a")
            .unwrap();
        assert_eq!(a["futureAccount"], serde_json::json!({"keep": [1, 2]}));
        assert_eq!(a["talkCapabilities"]["spreed"]["future"], Value::Bool(true));
        let b = accounts
            .iter()
            .find(|account| account["id"] == "b")
            .unwrap();
        assert_eq!(b["otherExtension"], "keep-b");

        let mut fewer = after.clone();
        fewer.accounts.retain(|account| account.id != "a");
        assert_eq!(store.save(&after, &fewer, None), Ok(()));
        let accounts = decode_accounts_json(&fixture.file);
        assert_eq!(accounts.len(), 1);
        assert!(accounts[0].get("futureAccount").is_none());
        assert_eq!(accounts[0]["otherExtension"], "keep-b");
    }

    #[test]
    fn legacy_reads_return_empty_for_missing_and_reject_duplicates() {
        let fixture = Fixture::new();
        fixture.write("[credentials]\na=one\na=two\n[credentialStoreFallback]\nb=fallback\n");
        let store = SettingsStore::new(fixture.file.clone());
        assert_eq!(
            store.read_legacy("missing", LegacySource::Credentials),
            Ok(String::new())
        );
        assert_eq!(
            store.read_legacy("a", LegacySource::Credentials),
            Err(SettingsError::Invalid)
        );
        assert_eq!(
            store.read_legacy("b", LegacySource::Fallback),
            Ok("fallback".into())
        );
        assert_eq!(
            fixture.read_string(),
            "[credentials]\na=one\na=two\n[credentialStoreFallback]\nb=fallback\n"
        );
    }

    #[test]
    fn legacy_migration_requires_verified_unchanged_sources() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut backend = MigrationKeyring::default();
        assert_eq!(migrate_credential(&settings, &mut backend, "alice"), Ok(()));
        assert_eq!(backend.writes, 1);
        assert!(
            backend
                .modes
                .iter()
                .all(|mode| *mode == CredentialWrite::CreateOnly)
        );
        let text = fixture.read_string();
        assert!(!text.contains("synthetic"));
        assert!(text.contains("bob="));
        assert_eq!(fixture.mode(), 0o600);
        assert_eq!(migrate_credential(&settings, &mut backend, "alice"), Ok(()));
        assert_eq!(backend.writes, 1);
        let mut other = MigrationKeyring::default();
        assert_eq!(migrate_credential(&settings, &mut other, "bob"), Ok(()));
        assert!(!fixture.read_string().contains("bob="));
        assert_eq!(other.writes, 1);
        let loaded = settings.load().unwrap();
        assert_eq!(loaded.active_account_id(true), "bob");
    }

    #[test]
    fn legacy_migration_locked_rejected_and_unverified_writes_preserve_file() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut backend = MigrationKeyring {
            locked: true,
            ..Default::default()
        };
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        assert_eq!(backend.writes, 0);
        backend.locked = false;
        backend.refuse = true;
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        backend.refuse = false;
        backend.bad_readback = true;
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        assert_eq!(fixture.read_string(), FIXTURE);
        backend.bad_readback = false;
        assert_eq!(migrate_credential(&settings, &mut backend, "alice"), Ok(()));
        assert_eq!(backend.writes, 2);
        assert!(!fixture.read_string().contains("synthetic"));
    }

    #[test]
    fn legacy_migration_readback_cannot_delete_a_source_changed_during_migration() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut backend = MigrationKeyring::default();
        let path = fixture.file.clone();
        let mut changed = FIXTURE.as_bytes().to_vec();
        changed.extend_from_slice(b"alice=changed\n");
        backend.after_write = Some(Box::new(move || {
            fs::write(&path, &changed).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }));
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        let text = fixture.read_string();
        assert!(text.contains("alice=changed"));
        assert!(text.contains("synthetic"));
    }

    #[test]
    fn legacy_migration_existing_destination_or_disagreeing_sources_are_not_overwritten() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut backend = MigrationKeyring {
            item: "distinct".into(),
            ..Default::default()
        };
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        assert_eq!(backend.writes, 0);
        assert_eq!(fixture.read_string(), FIXTURE);
        backend.item.clear();
        let different = format!("{FIXTURE}alice=other\n");
        fixture.write(&different);
        backend.writes = 0;
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        assert_eq!(backend.writes, 0);
        assert_eq!(fixture.read_string(), different);
    }

    #[test]
    fn legacy_migration_lock_contention_creates_no_temporary_credential() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut backend = MigrationKeyring::default();
        let lock = private_file::LockedDirectory::open(&fixture.root).unwrap();
        assert!(migrate_credential(&settings, &mut backend, "alice").is_err());
        assert_eq!(backend.writes, 0);
        assert_eq!(fixture.read_string(), FIXTURE);
        // A child can hold the same open file description between fork and exec.
        let _inherited = lock.as_fd().try_clone_to_owned().unwrap();
        drop(lock);
        assert_eq!(migrate_credential(&settings, &mut backend, "alice"), Ok(()));
        assert_eq!(backend.writes, 1);
        assert!(!fixture.read_string().contains("synthetic"));
    }

    #[test]
    fn legacy_migration_empty_entry_and_fallback_migrate_together() {
        let fixture = Fixture::new();
        let data = r#"[accounts]
list="@ByteArray([{\"id\":\"alice\"}])"
[credentials]
alice=
[credentialStoreFallback]
alice=synthetic
"#;
        fixture.write(data);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut backend = MigrationKeyring::default();
        assert_eq!(migrate_credential(&settings, &mut backend, "alice"), Ok(()));
        assert_eq!(backend.writes, 1);
        assert!(!fixture.read_string().contains("alice="));
    }

    #[test]
    fn legacy_migration_unsupported_variants_and_duplicates_are_rejected() {
        let fixture = Fixture::new();
        let settings = SettingsStore::new(fixture.file.clone());
        for raw in ["@Variant(opaque)", "first, second", "a\nalice=b", r"\xd800"] {
            let data = format!(
                r#"[accounts]
list="@ByteArray([{{\"id\":\"alice\"}}])"
[credentials]
alice={raw}
"#
            );
            fixture.write(&data);
            let mut backend = MigrationKeyring::default();
            assert!(
                migrate_credential(&settings, &mut backend, "alice").is_err(),
                "{raw}"
            );
            assert_eq!(backend.writes, 0, "{raw}");
            assert_eq!(fixture.read_string(), data, "{raw}");
        }
    }

    #[test]
    fn session_only_login_cannot_consume_disk_credentials() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let settings = SettingsStore::new(fixture.file.clone());
        let mut session = SessionCredentials::default();
        assert_eq!(
            migrate_credential(&settings, &mut session, "alice"),
            Err(CredentialError::Unavailable)
        );
        session
            .write("alice", "temporary", CredentialWrite::CreateOnly)
            .unwrap();
        session.erase("alice").unwrap();
        assert_eq!(fixture.read_string(), FIXTURE);
    }

    #[test]
    fn login_reauth_switching_and_logout_publish_one_committed_snapshot() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for = events.clone();
        let observer_store = store.clone();
        let repo = AccountRepository::open_with_observer(
            Some(store.clone()),
            &mut backend,
            Some(Box::new(move |change, current| {
                assert_eq!(observer_store.load().unwrap(), current.clone());
                events_for.borrow_mut().push(change);
            })),
        );
        let mut repo = repo.unwrap();
        assert!(repo.active_credential().is_err());
        assert_eq!(repo.select("unknown"), Err(Error::Invalid));
        let mut unsafe_account = alice();
        unsafe_account.server_url = "https://userinfo@example.invalid".into();
        assert_eq!(
            repo.login(unsafe_account.clone(), "synthetic"),
            Err(Error::Invalid)
        );
        unsafe_account.server_url = "http://127.example.invalid".into();
        assert_eq!(repo.login(unsafe_account, "synthetic"), Err(Error::Invalid));
        assert!(events.borrow().is_empty());
        assert_eq!(repo.login(alice(), "synthetic-1"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        assert_eq!(id.len(), 36);
        assert_eq!(
            repo.profile().accounts[0].server_url,
            "https://example.invalid/cloud"
        );
        assert_eq!(repo.login(alice(), "synthetic-2"), Ok(()));
        assert_eq!(repo.active_credential().unwrap(), "synthetic-2");
        let mut renamed = alice();
        renamed.login_name = "alice-new".into();
        renamed.talk_capabilities.clear();
        assert_eq!(repo.login(renamed.clone(), "synthetic-3"), Ok(()));
        assert_eq!(repo.profile().accounts.len(), 1);
        assert_eq!(
            repo.profile().accounts[0].talk_capabilities.get("version"),
            Some(&Value::from(4))
        );
        assert_eq!(repo.profile().active_account_id(true), id);
        renamed.server_url = "https://other.invalid/cloud".into();
        assert_eq!(repo.login(renamed, "synthetic-4"), Ok(()));
        let second = repo.profile().active_account_id(true).to_string();
        assert_ne!(second, id);
        assert_eq!(repo.profile().accounts.len(), 2);
        assert_eq!(repo.select(&id), Ok(()));
        assert_eq!(repo.select(&id), Ok(()));
        let mut prefs = repo.profile().app.clone();
        prefs.last_active_account_id = second.clone();
        prefs.large_text = true;
        prefs.zoom_percent = 150;
        assert_eq!(repo.update_settings(prefs.clone()), Ok(()));
        assert_eq!(repo.update_settings(prefs), Ok(()));
        assert_eq!(repo.profile().active_account_id(true), id);
        assert_eq!(repo.active_credential().unwrap(), "synthetic-3");
        assert!(!fixture.read_string().contains("synthetic-"));
        let snapshot = repo.profile().clone();
        drop(repo);

        let mut restored_backend = keyring.clone();
        let restored = AccountRepository::open(Some(store.clone()), &mut restored_backend).unwrap();
        assert_eq!(restored.profile(), &snapshot);
        drop(restored);

        let mut backend2 = keyring.clone();
        let observer_store2 = store.clone();
        let events_for2 = events.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store.clone()),
            &mut backend2,
            Some(Box::new(move |change, current| {
                assert_eq!(observer_store2.load().unwrap(), current.clone());
                events_for2.borrow_mut().push(change);
            })),
        )
        .unwrap();
        assert_eq!(repo.remove(&id), Ok(()));
        assert_eq!(repo.profile().active_account_id(true), second);
        assert_eq!(keyring.read(&id), Ok(String::new()));
        assert_eq!(repo.remove(&second), Ok(()));
        assert!(repo.profile().accounts.is_empty());
        assert!(repo.profile().active_account_id(true).is_empty());
        assert_eq!(repo.remove(&second), Err(Error::Invalid));
        assert_eq!(
            *events.borrow(),
            vec![
                Change::Login,
                Change::Login,
                Change::Login,
                Change::Login,
                Change::Selection,
                Change::Settings,
                Change::Removal,
                Change::Removal,
            ]
        );
    }

    #[test]
    fn login_rejects_unsafe_or_incomplete_inputs_without_side_effects() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        for url in [
            "http://example.invalid",
            "http://127.example.invalid",
            "http://[::2]",
            "https://example.invalid/?foo",
            "https://example.invalid/#foo",
            "https://userinfo@example.invalid",
            "https://example.invalid/cloud//",
            " https://example.invalid// ",
            "https://example.invalid/a/%2e%2e/b",
            "https://example.invalid/cloud/%2E./b",
            "https://example.invalid/a/../b",
            "https://example.invalid/a//b",
            "https:/example.invalid/cloud",
        ] {
            let mut account = alice();
            account.server_url = url.into();
            assert_eq!(
                repo.login(account, "synthetic"),
                Err(Error::Invalid),
                "{url}"
            );
        }
        let mut empty_login = alice();
        empty_login.login_name.clear();
        assert_eq!(repo.login(empty_login, "synthetic"), Err(Error::Invalid));
        assert_eq!(repo.login(alice(), ""), Err(Error::Invalid));
        assert_eq!(repo.login(alice(), "bad\0secret"), Err(Error::Invalid));
        assert_eq!(keyring.writes(), 0);
        assert_eq!(calls.get(), 0);
        assert!(!fixture.file.exists());
    }

    #[test]
    fn account_changes_fail_before_credential_write_on_stale_snapshot() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store.clone()),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        assert_eq!(repo.login(alice(), "original"), Ok(()));
        let before = repo.profile().clone();
        let mut changed = before.clone();
        changed.app.zoom_percent = 160;
        assert_eq!(store.save(&before, &changed, None), Ok(()));
        assert_eq!(repo.login(alice(), "updated"), Err(Error::Conflict));
        assert_eq!(keyring.writes(), 1);
        assert_eq!(store.load().unwrap(), changed);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn reauth_conflict_after_credential_write_rolls_back_password() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        assert_eq!(repo.login(alice(), "original"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        let before = repo.profile().clone();
        let initial = fixture.read();
        let mut external = initial.clone();
        external.extend_from_slice(b"\n[external]\nnew=1\n");
        keyring.rewrite_on_write(fixture.file.clone(), external);
        assert_eq!(repo.login(alice(), "updated"), Err(Error::Conflict));
        assert!(fixture.read_string().contains("new=1"));
        assert_eq!(keyring.read(&id), Ok("original".into()));
        assert_eq!(repo.profile(), &before);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn removal_conflict_after_erase_restores_old_credential() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        assert_eq!(repo.login(alice(), "original"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        let before = repo.profile().clone();
        let mut external = fixture.read();
        external.extend_from_slice(b"\n[external]\nnew=1\n");
        keyring.rewrite_on_write(fixture.file.clone(), external);
        assert_eq!(repo.remove(&id), Err(Error::Conflict));
        assert!(fixture.read_string().contains("new=1"));
        assert_eq!(keyring.read(&id), Ok("original".into()));
        assert_eq!(repo.profile(), &before);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn lost_reply_after_credential_mutation_is_compensated_not_reported_committed() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        assert_eq!(repo.login(alice(), "original"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        let before = repo.profile().clone();
        let initial = fixture.read();

        keyring.set_lose_reply(true);
        assert_eq!(repo.login(alice(), "updated"), Err(Error::Credentials));
        assert_eq!(keyring.read(&id), Ok("original".into()));

        keyring.set_lose_reply(true);
        assert_eq!(repo.remove(&id), Err(Error::Credentials));
        assert_eq!(keyring.read(&id), Ok("original".into()));

        keyring.set_lose_reply(true);
        let mut second = alice();
        second.server_url = "http://[::1]:8080".into();
        assert_eq!(repo.login(second, "new"), Err(Error::Credentials));
        let attempted = keyring.attempted_id();
        assert_ne!(attempted, id);
        assert_eq!(keyring.read(&attempted), Ok(String::new()));
        assert_eq!(fixture.read(), initial);
        assert_eq!(repo.profile(), &before);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn unconfirmed_rollback_is_reported_without_clobbering_third_value() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        assert_eq!(repo.login(alice(), "original"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        let before = repo.profile().clone();
        let initial = fixture.read();
        keyring.external_after_write("external");
        assert_eq!(repo.login(alice(), "new"), Err(Error::Rollback));
        assert_eq!(keyring.read(&id), Ok("external".into()));
        assert_eq!(fixture.read(), initial);
        assert_eq!(repo.profile(), &before);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn locked_store_or_rejected_erase_leaves_committed_profile_unchanged() {
        let fixture = Fixture::new();
        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let store = SettingsStore::new(fixture.file.clone());
        let calls = Rc::new(Cell::new(0u32));
        let calls_for = calls.clone();
        let mut repo = AccountRepository::open_with_observer(
            Some(store),
            &mut backend,
            Some(Box::new(move |_, _| calls_for.set(calls_for.get() + 1))),
        )
        .unwrap();
        assert_eq!(repo.login(alice(), "original"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        let before = repo.profile().clone();
        let initial = fixture.read();

        keyring.set_locked(true);
        assert!(repo.login(alice(), "updated").is_err());
        keyring.set_locked(false);
        assert_eq!(keyring.read(&id), Ok("original".into()));

        keyring.set_refuse_erase(true);
        assert!(repo.remove(&id).is_err());
        assert_eq!(fixture.read(), initial);
        assert_eq!(repo.profile(), &before);
        assert_eq!(calls.get(), 1);
        assert_eq!(keyring.read(&id), Ok("original".into()));
    }

    #[test]
    fn legacy_reads_are_non_mutating_and_session_login_is_volatile() {
        let fixture = Fixture::new();
        fixture.write(LEGACY_BYTES);
        let store = SettingsStore::new(fixture.file.clone());
        let mut session = SessionCredentials::default();
        let mut temporary = AccountRepository::open(Some(store.clone()), &mut session).unwrap();
        assert_eq!(temporary.active_credential().unwrap(), "previous");
        assert_eq!(temporary.login(alice(), "temporary"), Ok(()));
        assert_eq!(temporary.active_credential().unwrap(), "temporary");
        assert_eq!(temporary.remove("a"), Ok(()));
        assert_eq!(fixture.read_string(), LEGACY_BYTES);
        drop(temporary);

        let keyring = Keyring::new();
        let mut backend = keyring.clone();
        let mut persistent = AccountRepository::open(Some(store), &mut backend).unwrap();
        assert_eq!(persistent.active_credential().unwrap(), "previous");
        keyring.set_locked(true);
        assert_eq!(persistent.active_credential(), Err(Error::Credentials));
        assert!(persistent.login(alice(), "new").is_err());
        assert_eq!(fixture.read_string(), LEGACY_BYTES);
        keyring.set_locked(false);
        assert_eq!(persistent.login(alice(), "new"), Ok(()));
        assert_eq!(persistent.active_credential().unwrap(), "new");
        let text = fixture.read_string();
        assert!(!text.contains("a=old"));
        assert!(!text.contains("a=previous"));
        assert!(text.contains("other=unrelated"));
    }

    #[test]
    fn temporary_mode_never_creates_or_writes_a_profile_file() {
        let fixture = Fixture::new();
        let store = SettingsStore::new(fixture.file.clone());
        let mut session = SessionCredentials::default();
        let mut repo = AccountRepository::open(Some(store), &mut session).unwrap();
        assert_eq!(repo.login(alice(), "temporary"), Ok(()));
        let id = repo.profile().active_account_id(true).to_string();
        let mut prefs = repo.profile().app.clone();
        prefs.last_active_account_id = "ignored".into();
        prefs.high_contrast = true;
        assert_eq!(repo.update_settings(prefs.clone()), Ok(()));
        assert_eq!(repo.update_settings(prefs), Ok(()));
        assert_eq!(repo.profile().app.last_active_account_id, id);
        assert!(repo.profile().app.high_contrast);
        assert_eq!(repo.select(&id), Ok(()));
        assert_eq!(repo.remove(&id), Ok(()));
        assert!(repo.profile().accounts.is_empty());
        assert!(!fixture.file.exists());

        fixture.write(LEGACY_BYTES);
        let store = SettingsStore::new(fixture.file.clone());
        let mut session = SessionCredentials::default();
        let mut repo = AccountRepository::open(Some(store), &mut session).unwrap();
        assert_eq!(repo.login(alice(), "temporary"), Ok(()));
        assert_eq!(repo.remove("a"), Ok(()));
        assert_eq!(fixture.read_string(), LEGACY_BYTES);
    }

    #[test]
    fn malformed_saved_profile_maps_to_settings_error() {
        let fixture = Fixture::new();
        fixture.write("[accounts]\nlist=not-json\n");
        let mut session = SessionCredentials::default();
        let store = SettingsStore::new(fixture.file.clone());
        assert_eq!(
            AccountRepository::open(Some(store), &mut session).err(),
            Some(Error::Settings)
        );
        let mut keyring = Keyring::new();
        let store = SettingsStore::new(fixture.file.clone());
        assert_eq!(
            AccountRepository::open(Some(store), &mut keyring).err(),
            Some(Error::Settings)
        );
    }

    struct TestChange {
        id: String,
        apply: Box<dyn FnMut() -> bool>,
        rollback: Box<dyn FnMut() -> bool>,
    }

    impl AccountChange for TestChange {
        fn id(&self) -> &str {
            &self.id
        }
        fn apply(&mut self) -> bool {
            (self.apply)()
        }
        fn rollback(&mut self) -> bool {
            (self.rollback)()
        }
    }

    #[test]
    fn settings_store_applies_and_compensates_credential_callbacks() {
        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let store = SettingsStore::new(fixture.file.clone());
        let before = store.load().unwrap();
        let mut after = before.clone();
        after.app.zoom_percent = 150;

        let rolled_back = Rc::new(Cell::new(0u32));
        let rolled_back_for = rolled_back.clone();
        let mut change = TestChange {
            id: "alice".into(),
            apply: Box::new(|| false),
            rollback: Box::new(move || {
                rolled_back_for.set(rolled_back_for.get() + 1);
                true
            }),
        };
        assert_eq!(
            store.save(&before, &after, Some(&mut change)),
            Err(SettingsError::Credentials)
        );
        assert_eq!(rolled_back.get(), 1);
        assert_eq!(fixture.read_string(), FIXTURE);

        let mut rollback_fails = TestChange {
            id: "alice".into(),
            apply: Box::new(|| false),
            rollback: Box::new(|| false),
        };
        assert_eq!(
            store.save(&before, &after, Some(&mut rollback_fails)),
            Err(SettingsError::Rollback)
        );

        let path = fixture.file.clone();
        let mut external = FIXTURE.as_bytes().to_vec();
        external.extend_from_slice(b"\n[external]\nnew=1\n");
        let rolled_back = Rc::new(Cell::new(0u32));
        let rolled_back_for = rolled_back.clone();
        let mut conflict = TestChange {
            id: "alice".into(),
            apply: Box::new(move || {
                fs::write(&path, &external).unwrap();
                true
            }),
            rollback: Box::new(move || {
                rolled_back_for.set(rolled_back_for.get() + 1);
                true
            }),
        };
        assert_eq!(
            store.save(&before, &after, Some(&mut conflict)),
            Err(SettingsError::Conflict)
        );
        assert_eq!(rolled_back.get(), 1);
        assert!(fixture.read_string().contains("new=1"));
        drop(fixture);

        let fixture = Fixture::new();
        fixture.write(FIXTURE);
        let store = SettingsStore::new(fixture.file.clone());
        let before = store.load().unwrap();
        let mut after = before.clone();
        after.app.zoom_percent = 150;
        if process::geteuid().as_raw() == 0 {
            return;
        }
        let root = fixture.root.clone();
        let root_apply = root.clone();
        let rollback_called = Rc::new(Cell::new(false));
        let rollback_called_for = rollback_called.clone();
        let mut write_fail = TestChange {
            id: "alice".into(),
            apply: Box::new(move || {
                fs::set_permissions(&root_apply, fs::Permissions::from_mode(0o500)).unwrap();
                true
            }),
            rollback: Box::new(move || {
                fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
                rollback_called_for.set(true);
                true
            }),
        };
        assert_eq!(
            store.save(&before, &after, Some(&mut write_fail)),
            Err(SettingsError::Io)
        );
        assert!(rollback_called.get());
        assert_eq!(fixture.read_string(), FIXTURE);
        assert_eq!(fixture.mode(), 0o600);
        assert!(
            fixture
                .entries()
                .iter()
                .all(|name| !name.starts_with(".talk-"))
        );
    }

    #[test]
    fn private_file_write_is_atomic_private_and_cleans_up_failures() {
        let fixture = Fixture::new();
        let target = fixture.root.join("NextcloudTalkQtNative.conf");
        private_file::write_private_file(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fixture.entries(), vec!["NextcloudTalkQtNative.conf"]);

        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        private_file::write_private_file(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fixture.entries(), vec!["NextcloudTalkQtNative.conf"]);

        let directory = rfs::openat(
            rfs::CWD,
            &fixture.root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        for bad in ["", ".", "..", "a/b", "/absolute"] {
            assert!(
                private_file::write_private_file_at(
                    directory.as_fd(),
                    std::ffi::OsStr::new(bad),
                    b"x"
                )
                .is_err()
            );
        }
        assert_eq!(fixture.entries(), vec!["NextcloudTalkQtNative.conf"]);
        assert!(private_file::write_private_file(Path::new("relative.conf"), b"x").is_err());

        let subdir = fixture.root.join("subdir");
        fs::create_dir(&subdir).unwrap();
        fs::write(subdir.join("child"), b"keep").unwrap();
        assert!(private_file::write_private_file(&subdir, b"x").is_err());
        assert_eq!(fs::read(subdir.join("child")).unwrap(), b"keep");
        assert_eq!(
            fixture.entries(),
            vec!["NextcloudTalkQtNative.conf", "subdir"]
        );
    }

    #[test]
    fn normalized_server_matches_saved_and_temporary_rules() {
        assert_eq!(
            normalized_account_server(" \t https://example.invalid/cloud/ \r\n"),
            "https://example.invalid/cloud"
        );
        assert_eq!(normalized_account_server("   "), "");
        assert_eq!(normalized_account_server("/"), "");
        assert_eq!(
            normalized_account_server("https://example.invalid//"),
            "https://example.invalid/"
        );
        assert!(is_safe_account_server("https://example.invalid/cloud"));
        assert!(is_safe_account_server("https://example.invalid/cloud/"));
        assert!(!is_safe_account_server("https://example.invalid//"));
    }

    #[test]
    fn literal_final_dot_and_separator_paths_are_rejected_without_side_effects() {
        let fixture = Fixture::new();
        let root = fixture.root.to_string_lossy().into_owned();
        let empty = DesktopProfile::default();
        let mut first = empty.clone();
        first.app.zoom_percent = 150;

        let valid_private = fixture.root.join("regular");
        private_file::write_private_file(&valid_private, b"keep").unwrap();
        let valid_settings = fixture.root.join("regular_settings");
        assert_eq!(
            SettingsStore::new(valid_settings.clone()).save(&empty, &first, None),
            Ok(())
        );

        let mut nul = fixture.root.as_os_str().to_os_string().into_vec();
        nul.extend_from_slice(b"/regular\0");
        let invalid_paths = vec![
            PathBuf::from(format!("{root}/regular/.")),
            PathBuf::from(format!("{root}/regular/..")),
            PathBuf::from(format!("{root}/regular/")),
            PathBuf::from(format!("{root}/")),
            PathBuf::from(format!("{root}/not_created/regular/.")),
            PathBuf::from(format!("{root}/not_created/regular/..")),
            PathBuf::from(format!("{root}/not_created/regular/")),
            PathBuf::from(OsString::from_vec(nul)),
            PathBuf::from("relative/regular"),
            PathBuf::from("."),
        ];
        for invalid in invalid_paths {
            assert!(
                private_file::write_private_file(&invalid, b"bad").is_err(),
                "{invalid:?}"
            );
            let store = SettingsStore::new(invalid.clone());
            assert_eq!(store.load(), Err(SettingsError::Invalid), "{invalid:?}");
            assert_eq!(
                store.save(&empty, &first, None),
                Err(SettingsError::Invalid),
                "{invalid:?}"
            );
            assert_eq!(
                store.save(&empty, &empty, None),
                Err(SettingsError::Invalid),
                "{invalid:?}"
            );
            assert!(!fixture.root.join("not_created").exists(), "{invalid:?}");
        }
        assert_eq!(fs::read(&valid_private).unwrap(), b"keep");
        assert!(valid_settings.exists());
    }

    #[test]
    fn permissive_umask_child() {
        let Ok(root) = std::env::var("TALK_PROFILE_UMASK_CHILD") else {
            return;
        };
        let root = PathBuf::from(root);
        let empty = DesktopProfile::default();
        let mut first = empty.clone();
        first.app.zoom_percent = 150;
        let settings_file = root
            .join("fresh_settings")
            .join("nested")
            .join("settings.conf");
        SettingsStore::new(settings_file)
            .save(&empty, &first, None)
            .unwrap();
        let private_target = root
            .join("fresh_private")
            .join("nested")
            .join("private.conf");
        private_file::write_private_file(&private_target, b"synthetic").unwrap();
        let existing_file = root.join("existing").join("fresh").join("settings.conf");
        SettingsStore::new(existing_file)
            .save(&empty, &first, None)
            .unwrap();
    }

    #[test]
    fn permissive_umask_creates_private_new_directories_and_keeps_existing_modes() {
        let fixture = Fixture::new();
        let existing = fixture.root.join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        let exe = std::env::current_exe().unwrap();
        let child = test_filter_name("permissive_umask_child");
        let output = Command::new("bash")
            .arg("-c")
            .arg(r#"umask 000; exec "$1" --exact "$2" --nocapture"#)
            .arg("profile-umask-child")
            .arg(&exe)
            .arg(&child)
            .env("TALK_PROFILE_UMASK_CHILD", &fixture.root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("permissive_umask_child") && stdout.contains("1 passed"),
            "child helper did not run: {stdout}"
        );
        for dir in [
            fixture.root.join("fresh_settings"),
            fixture.root.join("fresh_settings/nested"),
            fixture.root.join("fresh_private"),
            fixture.root.join("fresh_private/nested"),
            fixture.root.join("existing/fresh"),
        ] {
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700,
                "{dir:?}"
            );
        }
        assert_eq!(
            fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&fixture.root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for file in [
            fixture.root.join("fresh_settings/nested/settings.conf"),
            fixture.root.join("fresh_private/nested/private.conf"),
            fixture.root.join("existing/fresh/settings.conf"),
        ] {
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600,
                "{file:?}"
            );
        }
        assert_eq!(
            fs::read(fixture.root.join("fresh_private/nested/private.conf")).unwrap(),
            b"synthetic"
        );
    }

    #[test]
    fn partial_write_child() {
        let Ok(path) = std::env::var("TALK_PROFILE_RLIMIT_CHILD") else {
            return;
        };
        let store = SettingsStore::new(PathBuf::from(path));
        let before = store.load().unwrap();
        let mut after = before.clone();
        after.app.zoom_percent = before.app.zoom_percent + 1;
        assert_eq!(store.save(&before, &after, None), Err(SettingsError::Io));
    }

    #[test]
    fn partial_write_leaves_original_bytes_mode_and_no_temporary_sibling() {
        let fixture = Fixture::new();
        let mut data = FIXTURE.to_string();
        data.push_str("[other]\n; ");
        data.push_str(&"x".repeat(4096));
        data.push('\n');
        fixture.write(&data);
        let original = fixture.read();
        let exe = std::env::current_exe().unwrap();
        let child = test_filter_name("partial_write_child");
        let output = Command::new("bash")
            .arg("-c")
            .arg(r#"trap '' XFSZ; ulimit -f 1; exec "$1" --exact "$2" --nocapture"#)
            .arg("profile-rlimit-child")
            .arg(&exe)
            .arg(&child)
            .env("TALK_PROFILE_RLIMIT_CHILD", &fixture.file)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("partial_write_child") && stdout.contains("1 passed"),
            "child helper did not run: {stdout}"
        );
        assert_eq!(fixture.read(), original);
        assert_eq!(fixture.mode(), 0o600);
        assert_eq!(fixture.entries(), vec!["NextcloudTalkQtNative.conf"]);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ReadbackMode {
        Previous,
        Wrong,
        Unavailable,
    }

    struct ReadbackBackend {
        items: BTreeMap<String, String>,
        persistent: bool,
        mode: ReadbackMode,
        writes: u32,
    }

    impl ReadbackBackend {
        fn new(persistent: bool, mode: ReadbackMode) -> Self {
            let mut items = BTreeMap::new();
            items.insert("a".to_string(), "original".to_string());
            Self {
                items,
                persistent,
                mode,
                writes: 0,
            }
        }
    }

    impl CredentialBackend for ReadbackBackend {
        fn persistent(&self) -> bool {
            self.persistent
        }

        fn read(&mut self, id: &str) -> Result<String, CredentialError> {
            if self.writes > 0 {
                match self.mode {
                    ReadbackMode::Previous => {}
                    ReadbackMode::Wrong => return Ok("wrong".into()),
                    ReadbackMode::Unavailable => {
                        return Err(CredentialError::Unavailable);
                    }
                }
            }
            Ok(self.items.get(id).cloned().unwrap_or_default())
        }

        fn write(
            &mut self,
            id: &str,
            value: &str,
            _mode: CredentialWrite,
        ) -> Result<(), CredentialError> {
            self.writes += 1;
            match self.mode {
                ReadbackMode::Previous => {}
                ReadbackMode::Wrong => {
                    self.items.insert(id.to_string(), "wrong".to_string());
                }
                ReadbackMode::Unavailable => {
                    self.items.insert(id.to_string(), value.to_string());
                }
            }
            Ok(())
        }

        fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
            self.items.remove(id);
            Ok(())
        }
    }

    #[test]
    fn credential_readback_mismatch_or_unreadable_distinguishes_credentials_and_rollback() {
        for persistent in [true, false] {
            for (mode, expected) in [
                (ReadbackMode::Previous, Error::Credentials),
                (ReadbackMode::Wrong, Error::Rollback),
                (ReadbackMode::Unavailable, Error::Rollback),
            ] {
                let fixture = Fixture::new();
                fixture.write(LEGACY_BYTES);
                let store = SettingsStore::new(fixture.file.clone());
                let mut backend = ReadbackBackend::new(persistent, mode);
                let mut repo = AccountRepository::open(Some(store.clone()), &mut backend).unwrap();
                let before = repo.profile().clone();
                assert_eq!(
                    repo.login(alice(), "new-password"),
                    Err(expected),
                    "persistent={persistent} mode={mode:?}"
                );
                assert_eq!(fixture.read_string(), LEGACY_BYTES);
                assert_eq!(repo.profile(), &before);
                drop(repo);
                assert_eq!(store.load().unwrap(), before);
                assert_eq!(backend.writes, 1);
            }
        }
    }
}
