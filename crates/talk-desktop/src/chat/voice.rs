//! Keep a voice draft in memory until the account and room are reconfirmed.
use super::coordinator::Inner;
use crate::VoiceMode;
#[cfg(not(target_os = "linux"))]
use crate::media::voice::play;
use bytes::Bytes;
use slint::ComponentHandle;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::{io, time::Duration};
use talk_core::application::operations;
use tokio::sync::oneshot;
#[cfg(target_os = "linux")]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const RATE: u32 = 16000;
const BYTES_PER_SECOND: u32 = RATE * 2;
const LIMIT: usize = BYTES_PER_SECOND as usize * 120;
const HEADER: usize = 44;

// Mono 16-bit PCM, captured directly into a WAV with no temporary file.
fn finish_wav(mut data: Vec<u8>) -> io::Result<Bytes> {
    data.truncate(data.len() & !1);
    if data.len() < HEADER + BYTES_PER_SECOND as usize / 4 || data.len() > HEADER + LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let size = (data.len() - HEADER) as u32;
    data[..HEADER]
        .copy_from_slice(b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0........\x02\0\x10\0data....");
    data[4..8].copy_from_slice(&(size + 36).to_le_bytes());
    data[24..28].copy_from_slice(&RATE.to_le_bytes());
    data[28..32].copy_from_slice(&BYTES_PER_SECOND.to_le_bytes());
    data[40..44].copy_from_slice(&size.to_le_bytes());
    Ok(data.into())
}

#[cfg(target_os = "linux")]
fn pipewire(mode: &str) -> Command {
    let mut command = Command::new("/usr/bin/pw-cat");
    command
        .args([
            mode,
            "--raw",
            "--format=s16",
            "--channels=1",
            "--rate=16000",
            "-",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(target_os = "linux")]
async fn play(samples: Bytes) -> io::Result<()> {
    let mut player = pipewire("--playback").stdin(Stdio::piped()).spawn()?;
    player.stdin.take().unwrap().write_all(&samples).await?;
    if !player.wait().await?.success() {
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    Ok(())
}

async fn audio(
    clip: Option<Bytes>,
    mut stop: oneshot::Receiver<()>,
    playback: impl AsyncFnOnce(Bytes) -> io::Result<()>,
) -> io::Result<(Bytes, bool)> {
    if let Some(wav) = clip {
        let failed = tokio::select! {
            biased;
            result = stop => { result.map_err(|_| io::ErrorKind::Interrupted)?; false },
            result = playback(wav.slice(HEADER..)) => result.is_err(),
            _ = tokio::time::sleep(Duration::from_secs(125)) => true,
        };
        return Ok((wav, failed));
    }
    if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let wav = vec![0; HEADER];
    #[cfg(not(target_os = "linux"))]
    let wav = crate::media::voice::record(stop, wav, HEADER + LIMIT).await?;
    #[cfg(target_os = "linux")]
    let wav = {
        let mut recorder = pipewire("--record").stdout(Stdio::piped()).spawn()?;
        let mut samples = recorder.stdout.take().unwrap().take(LIMIT as u64);
        let mut data = wav;
        tokio::select! {
            result = stop => result.map_err(|_| io::ErrorKind::Interrupted)?,
            result = samples.read_to_end(&mut data) => {
                if result? != LIMIT { return Err(io::ErrorKind::UnexpectedEof.into()); }
            }
            _ = tokio::time::sleep(Duration::from_secs(120)) => (),
        }
        drop(recorder);
        data
    };
    Ok((finish_wav(wav)?, false))
}

fn describe_clip(view: &mut crate::PanelView, wav: &[u8]) {
    let pcm = &wav[HEADER..];
    view.seconds = pcm.len() as f32 / BYTES_PER_SECOND as f32;
    // Up to 48 bars with bounded sampling work even for a two-minute recording.
    let width = (pcm.len() / 2).div_ceil(48);
    let peaks = pcm
        .chunks(width * 2)
        .map(|part| {
            part.as_chunks::<2>()
                .0
                .iter()
                .step_by(width.div_ceil(128))
                .map(|pair| i16::from_le_bytes(*pair).unsigned_abs())
                .max()
                .unwrap_or(0) as f32
        })
        .collect::<Vec<_>>();
    let max = peaks.iter().copied().fold(1024.0, f32::max);
    view.levels = slint::ModelRc::new(slint::VecModel::from(
        peaks.into_iter().map(|p| p / max).collect::<Vec<_>>(),
    ));
}

impl Inner {
    pub(super) fn stop_audio(&self) {
        if let Some(stop) = self
            .state
            .borrow_mut()
            .panel
            .as_mut()
            .and_then(|p| p.stop_audio.take())
        {
            let _ = stop.send(());
        }
    }

    pub(super) fn audio_visibility(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.window().is_visible()
            || ui.get_backgrounded()
            || !ui.get_chat_visible()
            || ui.global::<crate::Preferences>().get_open()
            || !ui.get_preview_file().is_empty()
        {
            match ui.get_panel_view().voice {
                VoiceMode::Recording => self.close_panel(),
                VoiceMode::Playing => self.stop_audio(),
                _ => {}
            }
        }
    }

    // Android pauses the Activity for its permission dialog. Ask before
    // opening the recording panel, which must close on a genuine pause.
    // Operation::local also discards a late grant after a room/login change.
    #[cfg(target_os = "android")]
    pub(super) fn request_voice(&self) {
        let Some(target) = self.upload_target() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.get_show_mic() || self.ui_has_preedit(&ui) || ui.get_backgrounded() {
            return;
        }
        let destination = self.destination(target.room_token());
        let started = crate::android::stops();
        self.run_action(
            operations::Operation::local(destination, crate::driver::Action::Read, async {
                Ok(crate::android::request_capture(false, true).await.1)
            }),
            move |inner, result| {
                if crate::android::stops() != started
                    || inner.upload_target().as_ref() != Some(&target)
                {
                    return;
                }
                if matches!(result, Ok(true)) {
                    crate::android::hide_keyboard();
                    inner.voice(None);
                } else {
                    inner
                        .notice
                        .show("Allow microphone access to record a voice message.");
                }
            },
        );
    }

    pub(super) fn voice(&self, clip: Option<Bytes>) {
        let Some(target) = self.upload_target() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.get_show_mic() || self.ui_has_preedit(&ui) || ui.get_backgrounded() {
            return;
        }
        if self.ringing() {
            // Play consumed the review panel, so restore its unsent clip.
            if let Some(wav) = clip {
                self.review_voice(wav, target);
            }
            self.notice
                .show("Dismiss the incoming call before using voice messages.");
            return;
        }
        let room = target.room_token();
        let guard = self.destination(room);
        let mut menu = self.menu(room, "Voice message");
        menu.panel.voice = true;
        menu.view.voice = if let Some(wav) = &clip {
            describe_clip(&mut menu.view, wav);
            VoiceMode::Playing
        } else {
            VoiceMode::Recording
        };
        let (stop, rx) = oneshot::channel();
        menu.panel.stop_audio = Some(stop);
        menu.show(self);
        let ticket = self.lookup.get();
        let weak = self.me.clone();
        let runtime = self.runtime.clone();
        let _ = slint::spawn_local(async move {
            let result = runtime.spawn(audio(clip, rx, play)).await;
            let Some(i) = weak.upgrade() else { return };
            if i.lookup.get() != ticket
                || i.is_closing()
                || !i.ui.upgrade().is_some_and(|ui| ui.get_show_mic())
                || !i
                    .state
                    .borrow()
                    .app
                    .login()
                    .is_some_and(|login| guard.current(login))
            {
                return;
            }
            i.close_panel();
            match result {
                Ok(Ok((wav, failed))) => {
                    i.review_voice(wav, target);
                    if failed {
                        i.notice
                            .show("Playback failed. Your recording is still available.");
                    }
                }
                _ => i.notice.show(
                    "Voice message unavailable. Check microphone permission and the audio device.",
                ),
            }
        });
    }

    pub(super) fn review_voice(&self, wav: Bytes, target: crate::attachments::ConfirmationTarget) {
        let mut menu = self.menu(target.room_token(), "Review voice message");
        menu.panel.voice = true;
        menu.view.voice = VoiceMode::Review;
        describe_clip(&mut menu.view, &wav);
        let play = wav.clone();
        menu.item("Play", move |i| i.voice(Some(play)));
        menu.item("Send voice message", move |i| {
            if i.upload_target().as_ref() == Some(&target) {
                i.send_file(operations::voice_message(
                    i.destination(target.room_token()),
                    wav.into(),
                ));
            }
        });
        menu.show(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stopped_or_failed_playback_preserves_the_full_recording() {
        let (stop, rx) = oneshot::channel();
        stop.send(()).unwrap();
        let wav = finish_wav(vec![7; HEADER + 32000]).unwrap();
        assert_eq!(
            audio(Some(wav.clone()), rx, async |_| panic!())
                .await
                .unwrap(),
            (wav.clone(), false)
        );
        let (stop, rx) = oneshot::channel();
        drop(stop);
        assert!(
            audio(Some(wav.clone()), rx, async |_| panic!())
                .await
                .is_err()
        );
        let (stop, rx) = oneshot::channel();
        let stopped = audio(Some(wav.clone()), rx, async move |samples| {
            stop.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(samples);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(stopped, (wav.clone(), false));
        let (_stop, rx) = oneshot::channel();
        let failed = audio(Some(wav.clone()), rx, async |samples| {
            assert_eq!(samples.as_ref(), &wav[HEADER..]);
            assert_eq!(samples.as_ptr(), wav[HEADER..].as_ptr());
            Err(io::ErrorKind::BrokenPipe.into())
        })
        .await
        .unwrap();
        assert_eq!(failed, (wav, true));
    }

    #[test]
    fn bounded_wave_preserves_samples() {
        assert!(finish_wav(vec![0; HEADER]).is_err());
        assert!(finish_wav(vec![0; HEADER + LIMIT + 2]).is_err());
        let data = finish_wav(vec![7; HEADER + 32001]).unwrap();
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[40..44], &32000u32.to_le_bytes());
        assert_eq!(&data[HEADER..], &[7; 32000]);
    }
}
