use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::bus::{self, MAX_BUDGET};
use super::secrets::LinuxSecretService;
use crate::profile::{
    AccountRepository, CredentialBackend, CredentialError, CredentialWrite, LegacySource,
    SavedAccount, SettingsStore, migrate_credential,
};

static BUS_TEST_LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    root: PathBuf,
    address: String,
}

fn private_fixture() -> Fixture {
    let root = PathBuf::from(
        std::env::var_os("TALK_TEST_ROOT")
            .expect("private fake Secret Service test requires TALK_TEST_ROOT"),
    );
    let root_text = root.to_str().expect("private test root is UTF-8");
    let prefix = "/tmp/talk-private-bus.";
    let suffix = root_text
        .strip_prefix(prefix)
        .expect("TALK_TEST_ROOT must be a private bus root");
    assert!(
        suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "TALK_TEST_ROOT must match the private bus fixture"
    );
    let uid = rustix::process::getuid().as_raw();
    let run = root.join("run");
    let socket = run.join("bus");
    for directory in [&root, &run] {
        let metadata = fs::symlink_metadata(directory).expect("private fixture directory");
        assert!(
            metadata.file_type().is_dir()
                && metadata.uid() == uid
                && metadata.permissions().mode() & 0o777 == 0o700,
            "private fixture directory ownership and mode"
        );
    }
    let metadata = fs::symlink_metadata(&socket).expect("private fixture socket");
    assert!(
        metadata.file_type().is_socket() && metadata.uid() == uid,
        "private fixture socket"
    );
    let expected = format!("unix:path={}", socket.to_str().expect("socket path"));
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").expect("private bus address");
    let valid = address == expected
        || address
            .strip_prefix(&format!("{expected},guid="))
            .is_some_and(|guid| {
                guid.len() == 32 && guid.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
    assert!(
        valid,
        "DBUS_SESSION_BUS_ADDRESS must be the private bus socket"
    );
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        run.to_str(),
        "XDG_RUNTIME_DIR must be the private run directory"
    );
    Fixture { root, address }
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime")
}

struct ScopedFile {
    path: PathBuf,
}

impl ScopedFile {
    fn create(path: PathBuf) -> Self {
        fs::write(&path, b"1").expect("create fixture marker");
        Self { path }
    }
}

impl Drop for ScopedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[test]
fn local_session_address_validation_accepts_only_one_explicit_unix_socket() {
    for valid in [
        "unix:path=/tmp/talk-private-bus",
        "unix:path=%2Frun%2Fuser%2F1000%2Fbus",
        "unix:path=%2ftmp%2ftalk%20bus",
        "unix:path=/run/user/1000/bus,guid=0123456789abcdef0123456789abcdef",
        "unix:abstract=/tmp/talk-private-bus",
        "unix:abstract=talk-private-bus",
    ] {
        assert!(bus::is_local_session_address(valid), "{valid}");
    }
    for invalid in [
        "",
        "unix:path=%72elative",
        "unix:path=/tmp/%00bus",
        "unix:path=/tmp/%zz",
        "tcp:host=127.0.0.1,port=1",
        "unix:runtime=yes",
        "unix:tmpdir=/tmp",
        "unix:dir=/tmp",
        "unixexec:path=/bin/true",
        "autolaunch:",
        "unix:path",
        "unix:path=",
        "unix:path=relative",
        "unix:abstract=",
        "unix:abstract=,guid=0123456789abcdef0123456789abcdef",
        "unix:path=/tmp/a,runtime=yes",
        "unix:path=/tmp/a,guid=bad",
        "unix:path=/tmp/a;unix:path=/tmp/b",
        "unix:path=/tmp/a;tcp:host=127.0.0.1,port=1",
        " unix:path=/tmp/a",
    ] {
        assert!(!bus::is_local_session_address(invalid), "{invalid}");
    }
}

#[test]
fn budget_and_remaining_deadline_are_bounded() {
    assert_eq!(bus::bounded_budget(Duration::ZERO), Duration::ZERO);
    assert_eq!(
        bus::bounded_budget(Duration::from_millis(1)),
        Duration::from_millis(1)
    );
    assert_eq!(bus::bounded_budget(MAX_BUDGET), MAX_BUDGET);
    assert_eq!(
        bus::bounded_budget(Duration::from_millis(60_001)),
        Duration::ZERO
    );
    let now = Instant::now();
    assert_eq!(
        bus::remaining(now - Duration::from_millis(1)),
        Duration::ZERO
    );
    let short = bus::remaining(now + Duration::from_millis(100));
    assert!(short > Duration::ZERO && short <= Duration::from_millis(100));
    assert_eq!(bus::remaining(now + Duration::from_secs(120)), MAX_BUDGET);
    assert!(bus::is_valid_dbus_string("synthetic-α 🦊"));
    assert!(!bus::is_valid_dbus_string("a\0b"));
}

#[test]
#[ignore = "requires private fake Secret Service fixture"]
fn secret_service_metadata_migration_prompt_malformed_and_invalid_cases() {
    let fixture = private_fixture();
    let _guard = BUS_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let file = fixture.root.join("fixture.conf");
    fs::write(
        &file,
        r#"[accounts]
list="@ByteArray([{\"id\":\"demo\"}])"
[credentials]
demo=synthetic-α
"#,
    )
    .expect("write synthetic settings fixture");
    let settings = SettingsStore::new(file);
    assert!(settings.load().is_ok());

    let runtime = test_runtime();
    let mut backend = LinuxSecretService::new(fixture.address.clone(), runtime.handle().clone());

    let transient = ScopedFile::create(fixture.root.join("transient"));
    assert_eq!(backend.read("demo"), Err(CredentialError::Unavailable));
    assert_eq!(
        migrate_credential(&settings, &mut backend, "demo"),
        Err(CredentialError::Unavailable)
    );
    let retained = settings
        .read_legacy("demo", LegacySource::Credentials)
        .expect("legacy source");
    assert!(!retained.is_empty());
    drop(transient);

    assert_eq!(backend.read("demo"), Ok(String::new()));
    assert_eq!(migrate_credential(&settings, &mut backend, "demo"), Ok(()));
    let source = settings
        .read_legacy("demo", LegacySource::Credentials)
        .expect("legacy source");
    assert!(source.is_empty());
    assert_eq!(backend.read("demo"), Ok("synthetic-α".to_string()));
    assert_eq!(
        backend.write("demo", "different", CredentialWrite::CreateOnly),
        Err(CredentialError::Conflict)
    );
    assert_eq!(
        backend.write("demo", "changed 🦊", CredentialWrite::Replace),
        Ok(())
    );
    assert_eq!(backend.read("demo"), Ok("changed 🦊".to_string()));
    assert_eq!(backend.erase("demo"), Ok(()));
    assert_eq!(backend.read("demo"), Ok(String::new()));
    assert_eq!(backend.erase("demo"), Ok(()));

    assert_eq!(backend.read("locked"), Err(CredentialError::Unavailable));
    assert_eq!(backend.read("ambiguous"), Err(CredentialError::Conflict));
    assert_eq!(
        backend.write("ambiguous", "synthetic", CredentialWrite::CreateOnly),
        Err(CredentialError::Conflict)
    );
    assert_eq!(backend.erase("ambiguous"), Err(CredentialError::Conflict));
    assert_eq!(
        backend.read("wrong-session"),
        Err(CredentialError::Unavailable)
    );
    for key in ["nonempty-string", "nonempty-bytes", "wrong-array"] {
        assert_eq!(
            backend.write(key, "synthetic", CredentialWrite::CreateOnly),
            Err(CredentialError::Unavailable),
            "{key}"
        );
    }
    assert_eq!(
        backend.write("oversized-array", "synthetic", CredentialWrite::CreateOnly),
        Err(CredentialError::Unavailable)
    );
    assert_eq!(
        backend.read("many-items"),
        Err(CredentialError::Unavailable)
    );
    assert_eq!(
        backend.write("prompt", "synthetic", CredentialWrite::CreateOnly),
        Err(CredentialError::Unavailable)
    );
    assert_eq!(
        backend.erase("delete-prompt"),
        Err(CredentialError::Unavailable)
    );

    assert_eq!(
        backend.write("demo", "", CredentialWrite::Replace),
        Err(CredentialError::Invalid)
    );
    assert_eq!(
        backend.write("demo", "a\0b", CredentialWrite::Replace),
        Err(CredentialError::Invalid)
    );
    assert_eq!(
        backend.write("", "synthetic", CredentialWrite::CreateOnly),
        Err(CredentialError::Invalid)
    );
    assert_eq!(backend.read(""), Err(CredentialError::Invalid));
    assert_eq!(backend.read("a\0b"), Err(CredentialError::Invalid));
    assert_eq!(
        backend.read(&"a".repeat(1025)),
        Err(CredentialError::Invalid)
    );
    assert_eq!(
        backend.write("demo", &"x".repeat(64 * 1024 + 1), CredentialWrite::Replace),
        Err(CredentialError::Invalid)
    );
    assert_eq!(backend.erase(""), Err(CredentialError::Invalid));

    // Swapping the well-known owner after GetNameOwner must not route later
    // calls in this operation to the replacement owner.
    let owner_swap = ScopedFile::create(fixture.root.join("owner-swap"));
    assert_eq!(backend.read("owner-pinned"), Ok("pinned".to_string()));
    drop(owner_swap);
    assert_eq!(backend.read("post-swap"), Ok(String::new()));
}

#[test]
#[ignore = "requires private fake Secret Service fixture"]
fn kwallet_plain_sessions_add_second_account_and_switch_back() {
    let fixture = private_fixture();
    let _guard = BUS_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let runtime = test_runtime();
    let mut backend = LinuxSecretService::new(fixture.address.clone(), runtime.handle().clone());
    let settings = SettingsStore::new(fixture.root.join("accounts.conf"));
    {
        let mut accounts =
            AccountRepository::open(Some(settings.clone()), &mut backend).expect("open accounts");
        let first = SavedAccount {
            server_url: "https://example.invalid".to_string(),
            login_name: "alice".to_string(),
            display_name: "alice".to_string(),
            ..SavedAccount::default()
        };
        assert_eq!(accounts.login(first, "first"), Ok(()));
        let alice = accounts.profile().active_account_id(true).to_string();
        assert!(!alice.is_empty());

        let kwallet = ScopedFile::create(fixture.root.join("kwallet"));
        let second = SavedAccount {
            server_url: "https://example.invalid".to_string(),
            login_name: "bob".to_string(),
            display_name: "bob".to_string(),
            ..SavedAccount::default()
        };
        assert_eq!(accounts.login(second, "second"), Ok(()));
        let bob = accounts.profile().active_account_id(true).to_string();
        assert_ne!(bob, alice);
        drop(accounts);

        let mut reopened =
            AccountRepository::open(Some(settings.clone()), &mut backend).expect("reopen accounts");
        assert_eq!(reopened.profile().accounts.len(), 2);
        assert_eq!(reopened.profile().active_account_id(true), bob);
        assert_eq!(reopened.active_credential(), Ok("second".to_string()));
        assert_eq!(reopened.select(&alice), Ok(()));
        assert_eq!(reopened.active_credential(), Ok("first".to_string()));
        assert_eq!(reopened.remove(&bob), Ok(()));
        assert_eq!(reopened.remove(&alice), Ok(()));
        drop(kwallet);
    }
}

pub(super) fn fixture_address() -> String {
    private_fixture().address
}
