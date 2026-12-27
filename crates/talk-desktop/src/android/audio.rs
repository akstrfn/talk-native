//! OpenSL ES uses Android's communication route. Only a speaker test or
//! live call owns it. Playback and notifications keep their normal streams.
use super::activity;
use crate::media::inputs::Input;
use jni::{JValue, jni_sig, jni_str, objects::JString};

pub(crate) fn outputs() -> Vec<Input> {
    let devices = activity(|env, app| {
        let value = env
            .call_method(
                app,
                jni_str!("callOutputs"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        env.cast_local::<JString>(value)?.try_to_string(env)
    })
    .unwrap_or_default();
    let mut list = vec![Input {
        device: String::new(),
        label: "System output".into(),
    }];
    for line in devices.lines() {
        if let Some((id, label)) = line.split_once(':')
            && id.parse::<i32>().is_ok_and(|id| id != 0)
        {
            list.push(Input {
                device: id.into(),
                label: label.into(),
            });
        }
    }
    list
}

pub(crate) struct Route {
    owner: i32,
    // None means the request was rejected. Only an explicit switch
    // back to System output (0) may then follow the default route.
    device: Option<i32>,
}

fn device_id(device: &str) -> Option<i32> {
    if device.is_empty() {
        Some(0)
    } else {
        device.parse().ok()
    }
}

impl Route {
    pub(crate) fn open(device: &str) -> Option<Self> {
        if cfg!(any(test, talk_media_test)) {
            return Some(Self {
                owner: 0,
                device: Some(0),
            });
        }
        let device = device_id(device)?;
        activity(|env, app| {
            env.call_method(
                app,
                jni_str!("beginAudio"),
                jni_sig!("(I)I"),
                &[JValue::Int(device)],
            )?
            .i()
        })
        .filter(|id| *id != 0)
        .map(|owner| Self {
            owner,
            device: Some(device),
        })
    }

    pub(crate) fn select(&mut self, device: &str) {
        if self.owner != 0 {
            self.device = device_id(device).filter(|device| {
                activity(|env, app| {
                    env.call_method(
                        app,
                        jni_str!("routeAudio"),
                        jni_sig!("(II)Z"),
                        &[JValue::Int(self.owner), JValue::Int(*device)],
                    )?
                    .z()
                }) == Some(true)
            });
        }
    }

    pub(crate) fn ready(&self) -> bool {
        let Some(device) = self.device else {
            return false;
        };
        device == 0
            || activity(|env, app| {
                env.call_method(
                    app,
                    jni_str!("audioMatches"),
                    jni_sig!("(II)Z"),
                    &[JValue::Int(self.owner), JValue::Int(device)],
                )?
                .z()
            }) == Some(true)
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        if self.owner != 0 {
            activity(|env, app| {
                env.call_method(
                    app,
                    jni_str!("endAudio"),
                    jni_sig!("(I)V"),
                    &[JValue::Int(self.owner)],
                )?
                .v()
            });
        }
    }
}
