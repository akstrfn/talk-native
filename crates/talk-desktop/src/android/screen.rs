//! Android grants each screen capture once. The owning picker future
//! releases even an in-flight grant on cancellation or a superseding call.
use super::activity;
use gst::prelude::Cast as _;
use gst_app::AppSrc;
use jni::{JValue, jni_sig, jni_str, objects::JByteArray};
use std::time::{Duration, Instant};

pub(crate) struct Cast {
    id: i32,
    size: i32,
    stream: Option<AppSrc>,
    last: Option<Instant>,
}

impl Drop for Cast {
    fn drop(&mut self) {
        activity(|env, app| {
            env.call_method(
                app,
                jni_str!("stopScreen"),
                jni_sig!("(I)V"),
                &[JValue::Int(self.id)],
            )?
            .v()
        });
    }
}

pub(crate) async fn choose_screen() -> Result<Option<Cast>, ()> {
    let id = activity(|env, app| {
        env.call_method(app, jni_str!("chooseScreen"), jni_sig!("()I"), &[])?
            .i()
    })
    .filter(|id| *id > 0)
    .ok_or(())?;
    let mut cast = Cast {
        id,
        size: 0,
        stream: None,
        last: None,
    };
    loop {
        let state = cast.state().ok_or(())?;
        match state {
            -2 => return Ok(None),
            0 => tokio::time::sleep(Duration::from_millis(100)).await,
            n if n > 0 => {
                cast.size = n;
                return Ok(Some(cast));
            }
            _ => return Err(()),
        }
    }
}

impl Cast {
    fn state(&self) -> Option<i32> {
        activity(|env, app| {
            env.call_method(
                app,
                jni_str!("screenState"),
                jni_sig!("(I)I"),
                &[JValue::Int(self.id)],
            )?
            .i()
        })
    }

    pub(crate) fn connect(&mut self, source: &gst::Element) -> Result<(), &'static str> {
        self.stream = Some(
            source
                .clone()
                .downcast::<AppSrc>()
                .map_err(|_| "Screen capture unavailable.")?,
        );
        self.configure(self.size)
    }

    fn configure(&mut self, size: i32) -> Result<(), &'static str> {
        let width = size >> 16;
        let height = size & 65535;
        if !(2..=1280).contains(&width) || !(2..=1280).contains(&height) {
            return Err("Invalid screen dimensions.");
        }
        let src = self.stream.as_ref().ok_or("Screen capture unavailable.")?;
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .field("width", width)
            .field("height", height)
            .field("framerate", gst::Fraction::new(15, 1))
            .build();
        src.set_caps(Some(&caps));
        self.size = size;
        Ok(())
    }

    // An empty frame means the display is idle. A null result requires
    // updated caps if the content resized, or ends the share otherwise.
    pub(crate) fn update(&mut self) -> bool {
        if self
            .last
            .is_some_and(|t| t.elapsed() < Duration::from_millis(67))
        {
            return true;
        }
        self.last = Some(Instant::now());
        let Some(bytes) = activity(|env, app| {
            let frame = env
                .call_method(
                    app,
                    jni_str!("screenFrame"),
                    jni_sig!("(II)[B"),
                    &[JValue::Int(self.id), JValue::Int(self.size)],
                )?
                .l()?;
            if frame.is_null() {
                return Ok(None);
            }
            let frame = env.cast_local::<JByteArray>(frame)?;
            env.convert_byte_array(frame).map(Some)
        }) else {
            return false;
        };
        let Some(bytes) = bytes else {
            // The grant can already be back at its original dimensions
            // after two quick resizes. Retry any still-valid size.
            return self
                .state()
                .is_some_and(|size| self.configure(size).is_ok());
        };
        let len = (self.size >> 16) * (self.size & 65535) * 4;
        bytes.is_empty()
            || (bytes.len() == len as usize
                && self
                    .stream
                    .as_ref()
                    .is_some_and(|src| src.push_buffer(gst::Buffer::from_mut_slice(bytes)).is_ok()))
    }
}
