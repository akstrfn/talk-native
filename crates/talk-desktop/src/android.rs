//! Android host services. The activity reference belongs to android-activity
//! and may change if Android recreates the Activity in the same process.
pub(crate) mod audio;
pub(crate) mod login;
pub(crate) mod screen;
use std::path::PathBuf;
use std::sync::Mutex;

use jni::objects::{JObject, JString};
use jni::refs::Global;
use jni::{Env, JValue, JavaVM, jni_sig, jni_str};
use slint::ComponentHandle;
use slint::android::AndroidApp;
#[cfg(not(talk_media_test))]
use slint::android::android_activity::{MainEvent, PollEvent};

thread_local! {
    static WINDOW: std::cell::RefCell<slint::Weak<crate::Desktop>> = Default::default();
}

pub(crate) fn bind(ui: &crate::Desktop) {
    WINDOW.with_borrow_mut(|current| *current = ui.as_weak());
    ui.on_background_app(background);
}

// Pause can mean Android is asking for permission. Stop means the app
// actually left the foreground and previous requests must not auto-start.
static STOPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn stops() -> usize {
    STOPS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(not(talk_media_test))]
pub(crate) fn lifecycle(event: &PollEvent<'_>) {
    if matches!(event, PollEvent::Main(MainEvent::Stop | MainEvent::Destroy)) {
        STOPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let suspended = match event {
        PollEvent::Main(MainEvent::Resume { .. }) => false,
        PollEvent::Main(MainEvent::Pause | MainEvent::Stop | MainEvent::Destroy) => true,
        _ => return,
    };
    login::foreground(!suspended);
    if let Some(ui) = WINDOW.with_borrow(|current| current.upgrade()) {
        ui.set_suspended(suspended);
    }
}

use crate::accounts::ProfileSource;
use crate::host::HostError;
use crate::profile::{CredentialBackend, CredentialError, CredentialWrite, SettingsStore};

static APP: Mutex<Option<AndroidApp>> = Mutex::new(None);

pub(crate) struct Activity;

impl Activity {
    pub(crate) fn enter(app: AndroidApp) -> Self {
        *APP.lock().unwrap() = Some(app);
        Self
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        login::foreground(false);
        *APP.lock().unwrap() = None;
    }
}

pub(crate) fn directory() -> Option<PathBuf> {
    let path = APP.lock().ok()?.as_ref()?.internal_data_path()?;
    path.is_absolute().then(|| path.join("talk"))
}

fn activity<T>(
    call: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<T>,
) -> Option<T> {
    let app = APP.lock().ok()?.clone()?;
    JavaVM::singleton()
        .ok()?
        .attach_current_thread(|env| -> jni::errors::Result<_> {
            let raw = app.activity_as_ptr().cast();
            // SAFETY: AndroidApp owns the global activity reference for the
            // duration of this call. Borrow it without taking ownership.
            let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
            call(env, &activity)
        })
        .ok()
}

pub(crate) fn profile() -> Result<ProfileSource, HostError> {
    let root = directory().ok_or(HostError::Configuration("App data unavailable."))?;
    Ok(ProfileSource::saved(
        SettingsStore::new(root.join("profile.conf")),
        || Box::new(Credentials),
    ))
}

struct Credentials;

impl CredentialBackend for Credentials {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        if !crate::profile::valid_credential_id(id) {
            return Err(CredentialError::Invalid);
        }
        activity(|env, app| {
            let id = JString::new(env, id)?;
            let result = env
                .call_method(
                    app,
                    jni_str!("readCredential"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                    &[JValue::Object(&id)],
                )?
                .l()?;
            env.cast_local::<JString>(result)?.try_to_string(env)
        })
        .ok_or(CredentialError::Unavailable)
    }

    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        if !crate::profile::valid_credential_id(id) || value.is_empty() {
            return Err(CredentialError::Invalid);
        }
        if mode == CredentialWrite::CreateOnly && !self.read(id)?.is_empty() {
            return Err(CredentialError::Conflict);
        }
        activity(|env, app| {
            let id = JString::new(env, id)?;
            let value = JString::new(env, value)?;
            env.call_method(
                app,
                jni_str!("writeCredential"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"),
                &[JValue::Object(&id), JValue::Object(&value)],
            )?
            .v()
        })
        .ok_or(CredentialError::Unavailable)
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        if !crate::profile::valid_credential_id(id) {
            return Err(CredentialError::Invalid);
        }
        activity(|env, app| {
            let id = JString::new(env, id)?;
            env.call_method(
                app,
                jni_str!("eraseCredential"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[JValue::Object(&id)],
            )?
            .v()
        })
        .ok_or(CredentialError::Unavailable)
    }
}

pub(crate) struct Document {
    uri: String,
    name: String,
}

impl Document {
    pub(crate) fn file_name(&self) -> &std::ffi::OsStr {
        self.name.as_ref()
    }

    pub(crate) fn display(&self) -> &str {
        &self.name
    }
}

pub(crate) async fn choose_file() -> Result<Option<Document>, ()> {
    let request = activity(|env, app| {
        env.call_method(app, jni_str!("chooseDocument"), jni_sig!("()I"), &[])?
            .i()
    })
    .filter(|n| *n > 0)
    .ok_or(())?;
    let uri = loop {
        let reply = activity(|env, app| {
            let value = env
                .call_method(
                    app,
                    jni_str!("documentResult"),
                    jni_sig!("(I)Ljava/lang/String;"),
                    &[JValue::Int(request)],
                )?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            env.cast_local::<JString>(value)?
                .try_to_string(env)
                .map(Some)
        })
        .ok_or(())?;
        match reply {
            Some(uri) if uri.is_empty() => return Ok(None),
            Some(uri) if uri.len() <= 8192 && uri.starts_with("content://") => break uri,
            Some(_) => return Err(()),
            None => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    };
    tokio::task::spawn_blocking(move || {
        let name = activity(|env, app| {
            let uri = JString::new(env, &uri)?;
            let value = env
                .call_method(
                    app,
                    jni_str!("documentName"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                    &[JValue::Object(&uri)],
                )?
                .l()?;
            env.cast_local::<JString>(value)?.try_to_string(env)
        })
        .filter(|s| crate::attachments::valid_document_name(s))
        .ok_or(())?;
        Ok(Some(Document { uri, name }))
    })
    .await
    .map_err(|_| ())?
}

pub(crate) fn read_attachment(
    doc: &Document,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<u8>, crate::attachments::ReadError> {
    use crate::attachments::ReadError;
    use std::os::fd::FromRawFd;
    if cancelled() {
        return Err(ReadError::Cancelled);
    }
    let fd = activity(|env, app| {
        let uri = JString::new(env, &doc.uri)?;
        let name = JString::new(env, &doc.name)?;
        env.call_method(
            app,
            jni_str!("openDocument"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)I"),
            &[JValue::Object(&uri), JValue::Object(&name)],
        )?
        .i()
    })
    .filter(|fd| *fd >= 0)
    .ok_or(ReadError::NotRegular)?;
    // SAFETY: ParcelFileDescriptor.detachFd transfers ownership to Rust.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| ReadError::Io(e.kind()))?;
    if !meta.is_file() {
        return Err(ReadError::NotRegular);
    }
    crate::attachments::read_bounded(file, Some(meta.len()), cancelled)
}

pub(crate) fn background() {
    activity(|env, app| {
        env.call_method(app, jni_str!("background"), jni_sig!("()V"), &[])?
            .v()
    });
}

pub(crate) fn has_microphone() -> bool {
    activity(|env, app| {
        env.call_method(app, jni_str!("permissions"), jni_sig!("()I"), &[])?
            .i()
    })
    .is_some_and(|mask| mask & 2 != 0)
}

pub(crate) async fn request_capture(camera: bool, mic: bool) -> (bool, bool) {
    let started = stops();
    let mask = i32::from(camera) | (i32::from(mic) << 1);
    if mask == 0
        || activity(|env, app| {
            env.call_method(
                app,
                jni_str!("requestCapture"),
                jni_sig!("(I)Z"),
                &[JValue::Int(mask)],
            )?
            .z()
        }) != Some(true)
    {
        return (false, false);
    }
    loop {
        let grants = activity(|env, app| {
            env.call_method(app, jni_str!("captureResult"), jni_sig!("()I"), &[])?
                .i()
        })
        .unwrap_or_default();
        if stops() != started {
            return (false, false);
        }
        if grants >= 0 {
            return (camera && grants & 1 != 0, mic && grants & 2 != 0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

pub(crate) fn cameras() -> Vec<crate::media::inputs::Input> {
    let facing = activity(|env, app| {
        let value = env
            .call_method(
                app,
                jni_str!("cameras"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        env.cast_local::<JString>(value)?.try_to_string(env)
    })
    .unwrap_or_default();
    let mut ids: Vec<_> = facing.chars().enumerate().collect();
    ids.sort_by_key(|(_, side)| *side != 'F');
    ids.into_iter()
        .map(|(index, side)| crate::media::inputs::Input {
            device: index.to_string(),
            label: format!(
                "{} camera {}",
                if side == 'F' { "Front" } else { "Back" },
                index + 1
            ),
        })
        .collect()
}

pub(crate) fn display_rotation() -> Option<i32> {
    activity(|env, app| {
        env.call_method(app, jni_str!("displayRotation"), jni_sig!("()I"), &[])?
            .i()
    })
}

pub(crate) fn camera_rotation(id: i32) -> Option<i32> {
    activity(|env, app| {
        env.call_method(
            app,
            jni_str!("cameraRotation"),
            jni_sig!("(I)I"),
            &[JValue::Int(id)],
        )?
        .i()
    })
    .filter(|angle| *angle >= 0)
}

pub(crate) fn notify(title: &str, body: &str) {
    activity(|env, app| {
        let title = JString::new(env, title)?;
        let body = JString::new(env, body)?;
        env.call_method(
            app,
            jni_str!("message"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"),
            &[JValue::Object(&title), JValue::Object(&body)],
        )?
        .v()
    });
}

pub(crate) fn notification_permission(explicit: bool) {
    activity(|env, app| {
        env.call_method(
            app,
            jni_str!("notificationPermission"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(explicit)],
        )?
        .v()
    });
}

#[cfg(not(any(test, talk_media_test)))]
pub(crate) struct Call(i32);
#[cfg(not(any(test, talk_media_test)))]
impl Call {
    pub(crate) fn begin(allowed: talk_core::application::calls::Devices) -> Option<Self> {
        let mask = i32::from(allowed.camera) | (i32::from(allowed.mic) << 1);
        activity(|env, app| {
            env.call_method(
                app,
                jni_str!("beginCall"),
                jni_sig!("(I)I"),
                &[JValue::Int(mask)],
            )?
            .i()
        })
        .filter(|id| *id > 0)
        .map(Self)
    }
}

#[cfg(not(any(test, talk_media_test)))]
impl Drop for Call {
    fn drop(&mut self) {
        activity(|env, app| {
            env.call_method(
                app,
                jni_str!("endCall"),
                jni_sig!("(I)V"),
                &[JValue::Int(self.0)],
            )?
            .v()
        });
    }
}

pub(crate) fn incoming(ringing: bool) {
    activity(|env, app| {
        env.call_method(
            app,
            jni_str!("incoming"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(ringing)],
        )?
        .v()
    });
}

pub(crate) fn hide_keyboard() {
    activity(|env, app| {
        env.call_method(app, jni_str!("hideKeyboard"), jni_sig!("()V"), &[])?
            .v()
    });
}
