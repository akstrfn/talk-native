mod incoming;
use super::coordinator::Inner;
use crate::{
    CallView, Desktop, SoundTest, Tile,
    media::inputs::{Input, Inputs, Processing, Selection},
    media::{
        self, Frames,
        preview::{self, Monitor, Reading},
    },
};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use talk_core::application::calls::{
    Devices, Gesture, MeetingAction, Options, ParticipantStatus, Phase, Setup, Sharing, VideoLayout,
};

// Sample the latest frame more often than a 30 fps camera produces it.
// Matching the nominal frame period still loses frames to ordinary jitter.
const FRAME_TICK: Duration = Duration::from_millis(16);

// Joining an existing call starts quietly. Once connected, both sides
// get a fresh waiting tone if the last remote participant leaves.
enum Ringback {
    Calling(Option<Instant>),
    Joining,
    Established(Option<Instant>),
}

impl Ringback {
    fn update(&mut self, phase: &Phase, now: Instant) -> bool {
        match (phase, self) {
            (Phase::Connected, state) => *state = Self::Established(None),
            (Phase::Negotiating, state @ Self::Calling(_)) => *state = Self::Joining,
            (Phase::Waiting, Self::Calling(start) | Self::Established(start)) => {
                return now.duration_since(*start.get_or_insert(now)) < Duration::from_secs(30);
            }
            _ => {}
        }
        false
    }
}

impl CallView {
    pub(crate) fn set_quality(&mut self, stats: media::Snapshot) {
        let percent = |loss: Option<u32>| {
            loss.map_or_else(|| "—".into(), |n| format!("{}.{:01}%", n / 10, n % 10))
        };
        let mut rows = Vec::new();
        let mut add = |label: &str, value: String| {
            rows.push(crate::CallMetric {
                label: label.into(),
                value: value.into(),
            });
        };
        if let Some((w, h, fps)) = stats.incoming {
            add("Video received", format!("{w} × {h} · {fps} fps"));
        }
        if let Some((w, h, target)) = stats.camera {
            add(
                "Camera input",
                format!("{w} × {h} · {target} kbit/s target"),
            );
        }
        for (label, loss) in [
            ("Outgoing loss", stats.sent),
            ("Incoming loss", stats.received),
        ] {
            if loss.audio.is_some() || loss.video.is_some() {
                add(
                    label,
                    format!(
                        "Audio {} · Video {}",
                        percent(loss.audio),
                        percent(loss.video)
                    ),
                );
            }
        }
        if let Some(ms) = stats.rtt_ms {
            add("Round trip", format!("{ms} ms"));
        }
        if let Some(count) = stats.mic_overruns {
            add("Mic overruns", count.to_string());
        }
        self.quality = slint::ModelRc::new(VecModel::from(rows));
    }
}

#[derive(Default)]
pub(super) struct Presentation {
    listener: slint::Timer,
    alert: RefCell<Option<incoming::Alert>>,
    joined: Cell<bool>,
    hangup: RefCell<Option<Monitor>>,
    timer: slint::Timer,
    setup: RefCell<Option<Rc<Setup>>>,
    inputs: RefCell<Inputs>,
    routes: RefCell<Option<tokio::sync::watch::Sender<Selection>>>,
    last: RefCell<LastSetup>,
    preview: RefCell<Checks>,
    // Releasing a preview can outlast a cancelled join or a device switch.
    capture: preview::Locks,
}

#[derive(Default)]
struct LastSetup {
    routes: Selection,
    off: Devices,
}

impl LastSetup {
    fn initial(&self, allowed: Devices) -> Devices {
        Devices {
            mic: allowed.mic && !self.off.mic,
            camera: allowed.camera && !self.off.camera,
        }
    }

    fn remember_route(&mut self, command: &str, view: &CallView, chosen: &Selection) {
        // Other inputs may be placeholders for unplugged or forbidden devices.
        match command {
            "route-camera" if view.camera => self.routes.camera.clone_from(&chosen.camera),
            "route-mic" if view.mic => self.routes.mic.clone_from(&chosen.mic),
            "route-speaker" => self.routes.speaker.clone_from(&chosen.speaker),
            _ => {}
        }
    }

    fn remember(&mut self, view: &CallView, devices: Devices, routes: Selection) {
        // Keep choices hidden by room permissions or an unplugged device.
        if view.camera && !view.camera_missing {
            self.off.camera = !devices.camera;
            self.routes.camera = routes.camera;
        }
        if view.mic && !view.mic_missing {
            self.off.mic = !devices.mic;
            self.routes.mic = routes.mic;
        }
        self.routes.speaker = routes.speaker;
    }
}

#[derive(Default)]
struct Checks {
    camera: Option<Monitor>,
    mirror: preview::Mirror,
    mic: Option<Monitor>,
    speaker: Option<Monitor>,
}

fn next(check: &mut Option<Monitor>) -> Option<Reading> {
    let rx = check.as_mut()?;
    match rx.has_changed() {
        Ok(false) => None,
        Ok(true) => Some(rx.borrow_and_update().clone()),
        Err(_) => {
            let last = rx.borrow().clone();
            *check = None;
            Some(if matches!(last, Reading::Played) {
                last
            } else {
                Reading::Failed
            })
        }
    }
}

fn device(inputs: &[Input], index: i32) -> String {
    inputs
        .get(index as usize)
        .map(|i| i.device.clone())
        .unwrap_or_default()
}

// An empty ID selects the system default on Windows and Android. Only
// missing entries are invalid. Denied inputs remain off for listen-only calls.
fn route(available: bool, inputs: &[Input], index: i32) -> Option<String> {
    if available {
        inputs.get(index as usize).map(|input| input.device.clone())
    } else {
        Some(String::new())
    }
}

fn selection(inputs: &Inputs, ui: &Desktop) -> Option<Selection> {
    let view = ui.get_call_view();
    Some(Selection {
        speaker_request: 0,
        camera: route(view.camera, &inputs.cameras, ui.get_camera_index())?,
        mic: route(view.mic, &inputs.mics, ui.get_mic_index())?,
        speaker: route(true, &inputs.speakers, ui.get_speaker_index())?,
        processing: Processing {
            noise: ui.get_call_noise(),
            echo: ui.get_call_echo(),
            gain: ui.get_call_gain(),
        },
    })
}

fn labels(inputs: &[Input]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        inputs
            .iter()
            .map(|i| i.label.as_str().into())
            .collect::<Vec<_>>(),
    ))
}

impl Inner {
    pub(super) fn open_call(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_modal() || self.call.setup.borrow().is_some() {
            return;
        }
        let Some(setup) = self.state.borrow().app.login().and_then(|l| l.call_setup()) else {
            self.browser_call();
            return;
        };
        self.close_panel();
        self.present_setup(&ui, setup);
    }

    fn present_setup(&self, ui: &Desktop, setup: Setup) {
        self.call.hangup.take();
        crate::logging::event(if setup.invitation.is_some() {
            "call incoming"
        } else {
            "call setup"
        });
        self.call.alert.take();
        self.notice.dismiss();
        #[cfg(target_os = "android")]
        crate::android::hide_keyboard();
        ui.set_call_view(CallView {
            title: if setup.title.is_empty() {
                "Talk call".into()
            } else {
                setup.title.as_str().into()
            },
            status: "Finding devices…".into(),
            loading: true,
            mic: setup.allowed.mic,
            camera: setup.allowed.camera,
            consent: setup.consent,
            recording: setup.recording,
            joining: setup.joining,
            can_silence: setup.can_silence,
            can_raise: setup.can_raise,
            reactions: ModelRc::new(VecModel::from(
                setup
                    .reactions
                    .iter()
                    .map(|s| SharedString::from(s.as_str()))
                    .collect::<Vec<_>>(),
            )),
            ..Default::default()
        });
        let initial = self.call.last.borrow().initial(setup.allowed);
        ui.set_call_silent(false);
        ui.set_call_mic(initial.mic);
        ui.set_call_camera(initial.camera);
        ui.set_call_consent(false);
        let setup = Rc::new(setup);
        self.call.setup.replace(Some(setup.clone()));
        let allowed = setup.allowed;
        #[cfg(target_os = "android")]
        let started = crate::android::stops();
        let task = self
            .runtime
            .spawn(Inputs::discover(allowed.camera, allowed.mic));
        let weak = self.me.clone();
        let _ = slint::spawn_local(async move {
            let result = task.await;
            let Some(inner) = weak.upgrade() else { return };
            if !inner
                .call
                .setup
                .borrow()
                .as_ref()
                .is_some_and(|s| Rc::ptr_eq(s, &setup))
            {
                return;
            }
            let Some(ui) = inner.ui.upgrade() else { return };
            #[cfg(target_os = "android")]
            if crate::android::stops() != started {
                inner.interrupt_setup();
                return;
            }
            let Ok(inputs) = result else {
                inner.interrupt_setup();
                inner.notice.show("Could not list call devices.");
                return;
            };
            let saved = inner.call.last.borrow();
            let last = &saved.routes;
            let camera = inputs.cameras.iter().position(|i| i.device == last.camera);
            let mic = inputs.mics.iter().position(|i| i.device == last.mic);
            let speaker = inputs
                .speakers
                .iter()
                .position(|i| i.device == last.speaker);
            let mut view = ui.get_call_view();
            view.camera_missing = allowed.camera
                && (inputs.cameras.is_empty() || (!last.camera.is_empty() && camera.is_none()));
            view.mic_missing =
                allowed.mic && (inputs.mics.is_empty() || (!last.mic.is_empty() && mic.is_none()));
            drop(saved);
            if view.camera_missing {
                ui.set_call_camera(false);
            }
            if view.mic_missing {
                ui.set_call_mic(false);
            }
            view.camera = allowed.camera && !inputs.cameras.is_empty();
            view.mic = allowed.mic && !inputs.mics.is_empty();
            view.cameras = labels(&inputs.cameras);
            view.microphones = labels(&inputs.mics);
            view.speakers = labels(&inputs.speakers);
            if speaker.is_none() {
                view.sound = SoundTest::Failed;
            }
            view.loading = false;
            view.status = match (allowed.camera && !view.camera, allowed.mic && !view.mic) {
                (false, false) => "",
                _ if cfg!(target_os = "android") => {
                    "Check camera and microphone permissions or join with them off."
                }
                (true, true) => "No camera or microphone found. You can listen only.",
                (true, false) => "No camera found. You can join without video.",
                (false, true) => "No microphone found. You can join muted.",
            }
            .into();
            ui.set_call_view(view);
            ui.set_camera_index(camera.unwrap_or(0) as i32);
            ui.set_mic_index(mic.unwrap_or(0) as i32);
            ui.set_speaker_index(speaker.unwrap_or(0) as i32);
            inner.call.inputs.replace(inputs);
            #[cfg(target_os = "android")]
            crate::android::hide_keyboard();
            inner.start_checks(&ui);
        });
    }

    fn preview_allowed(&self, ui: &Desktop) -> bool {
        !ui.get_backgrounded()
            && ui.window().is_visible()
            && !ui.window().is_minimized()
            && self.call.setup.borrow().as_ref().is_some_and(|setup| {
                self.state
                    .borrow()
                    .app
                    .login()
                    .is_some_and(|login| login.setup_is_current(setup))
            })
    }

    fn start_checks(&self, ui: &Desktop) {
        if !self.preview_allowed(ui) {
            self.interrupt_setup();
            return;
        }
        self.check_device(ui, "camera");
        self.check_device(ui, "mic");
        let weak = self.me.clone();
        self.call
            .timer
            .start(slint::TimerMode::Repeated, FRAME_TICK, move || {
                let Some(inner) = weak.upgrade() else { return };
                let Some(ui) = inner.ui.upgrade() else { return };
                if !inner.preview_allowed(&ui) {
                    inner.interrupt_setup();
                    return;
                }
                inner.update_checks(&ui);
            });
    }

    fn check_device(&self, ui: &Desktop, command: &str) {
        let mut view = ui.get_call_view();
        let inputs = self.call.inputs.borrow();
        let locks = &self.call.capture;
        let mut checks = self.call.preview.borrow_mut();
        match command {
            "camera" => {
                ui.set_local_video(Image::default());
                view.camera_error = false;
                checks.camera = (view.camera && ui.get_call_camera()).then(|| {
                    checks.mirror.set(ui.get_mirror_camera());
                    preview::check(
                        &self.runtime,
                        locks.camera.clone(),
                        device(&inputs.cameras, ui.get_camera_index()),
                        preview::camera(checks.mirror.clone()),
                    )
                });
            }
            "mic" => {
                ui.set_mic_level(0.);
                view.mic_ready = false;
                view.mic_error = false;
                checks.mic = (view.mic && ui.get_call_mic()).then(|| {
                    preview::check(
                        &self.runtime,
                        locks.mic.clone(),
                        device(&inputs.mics, ui.get_mic_index()),
                        preview::microphone,
                    )
                });
            }
            "speaker" | "test" => {
                view.sound = if command == "test" {
                    SoundTest::Playing
                } else {
                    SoundTest::Idle
                };
                checks.speaker = (view.sound == SoundTest::Playing).then(|| {
                    preview::check(
                        &self.runtime,
                        locks.speaker.clone(),
                        device(&inputs.speakers, ui.get_speaker_index()),
                        preview::tone,
                    )
                });
            }
            _ => return,
        }
        ui.set_call_view(view);
    }

    fn update_checks(&self, ui: &Desktop) {
        let mut checks = self.call.preview.borrow_mut();
        let mut view = ui.get_call_view();
        let mut changed = false;
        checks.mirror.set(ui.get_mirror_camera());
        match next(&mut checks.camera) {
            Some(Reading::Video(frame)) => ui.set_local_video(Image::from_rgba8(frame)),
            Some(Reading::Failed) => {
                ui.set_local_video(Image::default());
                crate::logging::event("camera check failed");
                view.camera_error = true;
                changed = true;
            }
            _ => {}
        }
        match next(&mut checks.mic) {
            Some(Reading::Level(level)) => {
                ui.set_mic_level(level);
                changed |= !view.mic_ready;
                view.mic_ready = true;
            }
            Some(Reading::Failed) => {
                ui.set_mic_level(0.);
                view.mic_ready = false;
                crate::logging::event("microphone check failed");
                view.mic_error = true;
                changed = true;
            }
            _ => {}
        }
        if let Some(result) = next(&mut checks.speaker) {
            checks.speaker = None;
            view.sound = if matches!(result, Reading::Played) {
                SoundTest::Played
            } else {
                SoundTest::Failed
            };
            changed = true;
        }
        if changed {
            ui.set_call_view(view);
        }
    }

    fn stop_checks(&self, ui: &Desktop) {
        self.call.preview.take();
        self.call.timer.stop();
        ui.set_local_video(Image::default());
        ui.set_mic_level(0.);
    }

    pub(super) fn close_call(&self) {
        if let Some(id) = self.clear_call() {
            self.state
                .borrow_mut()
                .app
                .dismiss_invitation(id, false, || {});
        }
        // The live view also covers setup failures. Only a confirmed join
        // has a matching leave sound. Wait for call media to release output.
        if self.call.joined.replace(false)
            && self.has_live_login()
            && let Some(ui) = self.ui.upgrade()
            && ui.global::<crate::Preferences>().get_call_sound()
        {
            self.call.hangup.replace(Some(preview::check(
                &self.runtime,
                self.call.capture.speaker.clone(),
                self.call.last.borrow().routes.speaker.clone(),
                media::ring::ended,
            )));
        }
    }

    fn interrupt_setup(&self) {
        if let Some(id) = self.clear_call() {
            self.state.borrow_mut().app.interrupt_answer(id);
        }
    }

    fn clear_call(&self) -> Option<u64> {
        if self.call.setup.borrow().is_some() {
            crate::logging::event("call closed");
        }
        self.call.timer.stop();
        self.call.preview.take();
        self.call.inputs.take();
        self.call.routes.take();
        let invitation = self.call.setup.take().and_then(|s| s.invitation);
        self.state.borrow_mut().app.end_call();
        if let Some(ui) = self.ui.upgrade() {
            exit_fullscreen(&ui);
            ui.set_call_focus(-1);
            ui.set_call_speaker(-1);
            ui.set_call_mini(false);
            ui.set_call_preview_hidden(false);
            ui.set_call_tiles(Default::default());
            ui.set_local_video(Default::default());
            ui.set_call_view(Default::default());
            ui.set_call_consent(false);
        }
        invitation
    }

    pub(super) fn call_action(&self, command: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(setup) = self.call.setup.borrow().clone() else {
            return;
        };
        let mut view = ui.get_call_view();
        let devices = Devices {
            mic: ui.get_call_mic(),
            camera: ui.get_call_camera(),
        };
        match command {
            "camera" | "mic" | "speaker" | "test" if !view.live && !view.loading => {
                if !self.preview_allowed(&ui) {
                    self.interrupt_setup();
                    return;
                }
                if command == "camera" && view.camera_missing {
                    view.camera_missing = false;
                    ui.set_call_view(view);
                } else if command == "mic" && view.mic_missing {
                    view.mic_missing = false;
                    ui.set_call_view(view);
                }
                self.check_device(&ui, command);
            }
            "browser" if !view.live => {
                self.close_call();
                if let Some(url) = self.conversation_url(&setup.token)
                    && !self.browser.open(&url)
                {
                    self.notice.show("Could not open the call in your browser.");
                }
            }
            "leave" => {
                self.close_call();
                ui.invoke_focus_routing();
                self.schedule_read();
            }
            "end-meeting" | "record-video" | "record-audio" | "stop-recording" if view.live => {
                let action = match command {
                    "end-meeting" => MeetingAction::EndForEveryone,
                    "record-video" => MeetingAction::RecordVideo,
                    "record-audio" => MeetingAction::RecordAudio,
                    _ => MeetingAction::StopRecording,
                };
                self.state.borrow_mut().app.meeting_action(action);
            }
            _ if view.live && command.starts_with("mute-peer ") => {
                self.state
                    .borrow_mut()
                    .app
                    .call_gesture(Gesture::Mute(command[10..].to_string()));
            }
            "hand" if view.live => self
                .state
                .borrow_mut()
                .app
                .call_gesture(Gesture::ToggleHand),
            _ if view.live && command.starts_with("react ") => {
                self.state
                    .borrow_mut()
                    .app
                    .call_gesture(Gesture::React(command[6..].to_string()));
            }
            "share" if view.live => self.state.borrow().app.toggle_screen_share(),
            "fullscreen" if view.live => {
                let enter = !ui.window().is_fullscreen();
                ui.window().set_fullscreen(enter);
                ui.set_call_fullscreen(enter);
            }
            "minimize" if view.live => {
                exit_fullscreen(&ui);
                ui.set_call_mini(!ui.get_call_mini());
                if ui.get_call_mini() {
                    ui.invoke_focus_routing();
                }
                self.schedule_read();
            }
            "route-camera" | "route-mic" | "route-speaker" | "processing" if view.live => {
                if let Some(tx) = self.call.routes.borrow().as_ref() {
                    let Some(mut chosen) = selection(&self.call.inputs.borrow(), &ui) else {
                        return;
                    };
                    self.call
                        .last
                        .borrow_mut()
                        .remember_route(command, &view, &chosen);
                    chosen.speaker_request =
                        tx.borrow().speaker_request + u64::from(command == "route-speaker");
                    tx.send_replace(chosen);
                }
            }
            "mic" | "camera"
                if view.live
                    && (if command == "camera" {
                        view.camera
                    } else {
                        view.mic
                    }) =>
            {
                self.state
                    .borrow()
                    .app
                    .toggle_call_device(command == "camera");
            }
            "join" if !view.live && !view.loading => {
                self.update_checks(&ui);
                view = ui.get_call_view();
                if (devices.camera && (!view.camera || ui.get_local_video().size().width == 0))
                    || (devices.mic && (!view.mic || !view.mic_ready))
                    || matches!(view.sound, SoundTest::Playing | SoundTest::Failed)
                {
                    return;
                }
                let inputs = self.call.inputs.borrow();
                let Some(selected) = selection(&inputs, &ui) else {
                    view.status = "Choose a device before joining.".into();
                    ui.set_call_view(view);
                    return;
                };
                drop(inputs);
                self.stop_checks(&ui);
                let capture = self.call.capture.clone();
                let (ring, ringing) = tokio::sync::watch::channel(false);
                let silent = setup.can_silence && ui.get_call_silent();
                let mut ringback = if setup.joining || silent {
                    Ringback::Joining
                } else {
                    Ringback::Calling(None)
                };
                let options = Options {
                    silent,
                    available: Devices {
                        camera: view.camera,
                        mic: view.mic,
                    },
                    devices,
                    consent: ui.get_call_consent(),
                    force: view.conflict,
                };
                let frames = Frames::default();
                frames.mirror.set(ui.get_mirror_camera());
                let sink = frames.clone();
                let (tx, routes) = tokio::sync::watch::channel(selected.clone());
                if !self
                    .state
                    .borrow_mut()
                    .app
                    .start_call((*setup).clone(), options, move |m| {
                        media::start(m, sink, routes, capture, ringing)
                    })
                {
                    self.interrupt_setup();
                    self.notice
                        .show("The call isn’t ready. Check the conversation and try again.");
                    return;
                }
                self.call.routes.replace(Some(tx));
                self.call
                    .last
                    .borrow_mut()
                    .remember(&view, devices, selected);
                ui.invoke_message_tone(false);
                crate::logging::event("call connecting");
                view.live = true;
                view.conflict = false;
                view.status = "Connecting to Talk…".into();
                ui.set_call_view(view);
                let weak = self.me.clone();
                let tiles = Rc::new(VecModel::default());
                ui.set_call_tiles(tiles.clone().into());
                let mut peers: Arc<[ParticipantStatus]> = Arc::default();
                let mut last_layout = None;
                let mut last_quality = None;
                let mut last_tick = None;
                self.call
                    .timer
                    .start(slint::TimerMode::Repeated, FRAME_TICK, move || {
                        let Some(inner) = weak.upgrade() else { return };
                        let Some(ui) = inner.ui.upgrade() else { return };
                        if let Some(mut notice) = frames.take_route_notice() {
                            if let Some((request, previous)) = notice.restore_output
                                && !frames.output_paused()
                                && let Some(tx) = inner.call.routes.borrow().as_ref()
                                && let Some(index) = inner.call.inputs.borrow().speakers.iter().position(|i| i.device == previous)
                                && tx.send_if_modified(|selection| {
                                    if selection.speaker_request != request {
                                        return false;
                                    }
                                    selection.speaker.clone_from(&previous);
                                    true
                                })
                            {
                                ui.set_speaker_index(index as i32);
                                inner.call.last.borrow_mut().routes.speaker = previous;
                                notice.messages.push("Could not switch speakers. The previous output is still in use.");
                            }
                            if !notice.messages.is_empty() {
                                inner.notice.show(&notice.messages.join("\n"));
                            }
                        }
                        let status = inner.state.borrow_mut().app.call_status();
                        let Some(status) = status else {
                            return inner.close_call();
                        };
                        inner.call.joined.set(status.joined);
                        // Desktop focus can move to another window while
                        // the call remains visible beside it.
                        let visible = !ui.get_call_mini()
                            && ui.window().is_visible()
                            && !ui.window().is_minimized()
                            && !ui.get_suspended();
                        let preview = status.devices.camera && !ui.get_call_preview_hidden();
                        frames.mirror.set(ui.get_mirror_camera());
                        frames.set_video_visible(visible, preview);
                        if crate::logging::detailed() {
                            let tick = (status.phase == Phase::Connected
                                && visible
                                && !ui.get_backgrounded())
                            .then(std::time::Instant::now);
                            if let (Some(last), Some(now)) = (last_tick, tick)
                                && now.duration_since(last) >= Duration::from_millis(250)
                            {
                                crate::logging::call_ui_gap(now.duration_since(last));
                            }
                            last_tick = tick;
                        }
                        let mut view = ui.get_call_view();
                        let ringing = ringback.update(&status.phase, inner.now());
                        let returning = matches!(ringback, Ringback::Established(_));
                        let audible = ringing && ui.global::<crate::Preferences>().get_call_sound();
                        if *ring.borrow() != audible {
                            ring.send_replace(audible);
                        }
                        let text = match status.phase {
                            Phase::Connecting => "Connecting to Talk…",
                            Phase::StartingMedia => "Starting call devices…",
                            Phase::Joining => "Joining the call…",
                            Phase::Waiting | Phase::Negotiating | Phase::Connected
                                if frames.output_paused() =>
                            {
                                "Audio paused · choose output"
                            }
                            Phase::Waiting if returning => "Waiting for others to rejoin…",
                            Phase::Waiting if ringing => "Calling…",
                            Phase::Waiting => "Waiting for others to join",
                            Phase::Negotiating if returning => "Reconnecting…",
                            Phase::Negotiating => "Connecting media…",
                            Phase::Connected => "In call",
                            Phase::Conflict => {
                                crate::logging::event("call conflict");
                                exit_fullscreen(&ui);
                                ui.set_call_mini(false);
                                view.live = false;
                                view.conflict = true;
                                view.status = Default::default();
                                ui.set_call_view(view);
                                #[cfg(target_os = "android")]
                                crate::android::hide_keyboard();
                                inner.start_checks(&ui);
                                return;
                            }
                            Phase::Ended(reason) => {
                                inner.close_call();
                                if !reason.is_empty() {
                                    crate::logging::event("call failed");
                                    inner.notice.show(&reason);
                                }
                                return;
                            }
                        };
                        if view.status != text {
                            crate::logging::event(text);
                        }
                        let sharing =
                            matches!(status.sharing, Sharing::Selecting | Sharing::Active);
                        let note = match status.sharing {
                            Sharing::Idle => "",
                            Sharing::Selecting => "Choose a window or screen…",
                            Sharing::Active => "Sharing your screen",
                            Sharing::Failed if cfg!(target_os = "linux") => {
                                "Couldn’t share. Check the desktop portal and try again."
                            }
                            Sharing::Failed => {
                                "Couldn’t share. Check screen capture permission and try again."
                            }
                            Sharing::MissingPlugin if cfg!(target_os = "linux") => {
                                "Install gst-plugin-pipewire to share your screen."
                            }
                            Sharing::MissingPlugin => {
                                "Screen capture unavailable. Check your installation."
                            }
                        };
                        let gestures = status.joined && !status.participants.is_empty();
                        let quality = frames.take_quality().filter(|q| Some(*q) != last_quality);
                        if quality.is_some()
                            || view.status != text
                            || view.recording != status.recording
                            || view.can_mute != status.can_mute
                            || view.can_end != status.can_end
                            || view.can_record != status.can_record
                            || view.changing != status.changing
                            || view.meeting_note != status.meeting_note
                            || view.can_share != status.can_share
                            || view.share_note != note
                            || view.gestures != gestures
                            || view.raised != status.raised
                            || view.reaction != status.reaction.as_str()
                            || view.sharing != sharing
                        {
                            if let Some(stats) = quality {
                                view.set_quality(stats);
                                last_quality = quality;
                            }
                            view.can_mute = status.can_mute;
                            view.can_end = status.can_end;
                            view.can_record = status.can_record;
                            view.changing = status.changing;
                            view.meeting_note = status.meeting_note.into();
                            view.gestures = gestures;
                            view.raised = status.raised;
                            view.reaction = status.reaction.as_str().into();
                            view.sharing = sharing;
                            view.can_share = status.can_share;
                            view.share_note = note.into();
                            view.recording = status.recording;
                            view.status = text.into();
                            ui.set_call_view(view);
                        }
                        if ui.get_call_mic() != status.devices.mic {
                            ui.set_call_mic(status.devices.mic);
                        }
                        if ui.get_call_camera() != status.devices.camera {
                            ui.set_call_camera(status.devices.camera);
                        }
                        let local = frames.take("");
                        if !preview {
                            if ui.get_local_video().size().width > 0 {
                                ui.set_local_video(Image::default());
                            }
                        } else if visible && let Some(frame) = local {
                            ui.set_local_video(Image::from_rgba8(frame));
                        }
                        if !Arc::ptr_eq(&peers, &status.participants) {
                            if peers != status.participants {
                                last_layout = None;
                                let focus = ui.get_call_focus();
                                if focus == -1
                                    && let Some(i) = status.participants.iter().position(|p| {
                                        p.screen && !peers.iter().any(|old| old.id == p.id)
                                    })
                                {
                                    ui.set_call_focus(i as i32);
                                } else if focus >= 0 {
                                    let selected = peers.get(focus as usize).and_then(|old| {
                                        status.participants.iter().position(|p| p.id == old.id)
                                    });
                                    ui.set_call_focus(selected.map_or(-1, |i| i as i32));
                                }
                                update_tiles(&tiles, &peers, &status.participants);
                            }
                            peers = status.participants;
                        }
                        let speaker = frames.speaker(&peers);
                        if ui.get_call_speaker() != speaker {
                            ui.set_call_speaker(speaker);
                        }
                        let main = ui.get_call_main();
                        if last_layout != Some((main, visible)) {
                            let layout = if !visible {
                                VideoLayout::Thumbnails
                            } else if main < 0 {
                                VideoLayout::Grid
                            } else if let Some(peer) =
                                peers.get(main as usize).filter(|p| !p.screen)
                            {
                                VideoLayout::Focus(peer.id.clone())
                            } else {
                                VideoLayout::Thumbnails
                            };
                            inner.state.borrow().app.call_layout(layout);
                            last_layout = Some((main, visible));
                        }
                        update_frames(&tiles, &peers, &frames, !visible);
                    });
            }
            _ => {}
        }
    }
}

fn exit_fullscreen(ui: &Desktop) {
    if ui.get_call_fullscreen() {
        ui.window().set_fullscreen(false);
        ui.set_call_fullscreen(false);
    }
}

// A participant can mute or reconnect without sending another video frame.
// Keep the last frame for unchanged peers when the grid is reordered.
fn update_tiles(
    tiles: &VecModel<Tile>,
    previous: &[ParticipantStatus],
    peers: &[ParticipantStatus],
) {
    let rows: Vec<_> = peers
        .iter()
        .map(|peer| {
            let frame = previous
                .iter()
                .position(|old| old.id == peer.id)
                .filter(|_| peer.devices.camera && !peer.connecting)
                .and_then(|i| tiles.row_data(i))
                .map(|tile| tile.frame)
                .unwrap_or_default();
            Tile {
                name: if peer.name.is_empty() {
                    "Participant"
                } else {
                    &peer.name
                }
                .into(),
                session: peer.id.as_str().into(),
                raised: peer.raised,
                reaction: peer.reaction.as_str().into(),
                screen: peer.screen,
                muted: !peer.screen && !peer.devices.mic,
                connecting: peer.connecting,
                frame,
            }
        })
        .collect();
    tiles.set_vec(rows);
}

fn update_frames(
    tiles: &VecModel<Tile>,
    peers: &[ParticipantStatus],
    frames: &Frames,
    hidden: bool,
) {
    for (i, peer) in peers.iter().enumerate() {
        // A static screen may not send another frame when restored.
        if hidden && peer.screen && !peer.connecting && peer.devices.camera {
            continue;
        }
        // Discard queued frames during restart or mute, even in compact mode.
        if let Some(frame) = frames.take(&peer.id)
            && !hidden
            && !peer.connecting
            && peer.devices.camera
            && let Some(mut tile) = tiles.row_data(i)
        {
            tile.frame = Image::from_rgba8(frame);
            tiles.set_row_data(i, tile);
        }
    }
}

#[test]
fn ringback_restarts_only_after_a_connection() {
    let now = Instant::now();
    let later = now + Duration::from_secs(30);
    let mut outgoing = Ringback::Calling(None);
    assert!(outgoing.update(&Phase::Waiting, now));
    assert!(!outgoing.update(&Phase::Waiting, later));
    let mut answered = Ringback::Calling(None);
    assert!(!answered.update(&Phase::Negotiating, now));
    assert!(!answered.update(&Phase::Waiting, now));
    for mut ringback in [outgoing, Ringback::Joining] {
        assert!(!ringback.update(&Phase::Waiting, later));
        assert!(!ringback.update(&Phase::Connected, later));
        assert!(ringback.update(&Phase::Waiting, later));
        assert!(!ringback.update(&Phase::Negotiating, later));
        assert!(!ringback.update(&Phase::Waiting, later + Duration::from_secs(30)));
    }
}

#[test]
fn system_default_is_selectable_and_missing_routes_cannot_open_an_input() {
    let inputs = [Input {
        label: "System microphone".into(),
        device: String::new(),
    }];
    assert_eq!(route(true, &inputs, 0), Some(String::new()));
    assert_eq!(route(true, &inputs, -1), None);
    assert_eq!(route(true, &[], 0), None);
    assert_eq!(route(false, &[], 0), Some(String::new()));
}

#[test]
fn restricted_rooms_and_unplugged_devices_keep_pre_call_choices() {
    let mut last = LastSetup::default();
    let both = Devices {
        camera: true,
        mic: true,
    };
    let camera_only = Devices {
        camera: true,
        mic: false,
    };
    let routes = Selection {
        speaker_request: 0,
        processing: Processing::default(),
        camera: "camera-2".into(),
        mic: "headset".into(),
        speaker: "output".into(),
    };
    assert!(last.initial(both) == both);
    let mut setup = CallView {
        camera: true,
        mic: true,
        ..Default::default()
    };
    last.remember(&setup, camera_only, routes.clone());
    let none = Devices::default();
    assert!(last.initial(none) == none);
    last.remember(&CallView::default(), none, Selection::default());
    setup.camera_missing = true;
    let mut fallback = routes.clone();
    fallback.camera = "another camera".into();
    fallback.speaker.clear();
    last.remember(&setup, none, fallback.clone());
    assert!(last.initial(both) == camera_only);
    assert_eq!(last.routes.camera, routes.camera);
    assert_eq!(last.routes.mic, routes.mic);
    assert!(last.routes.speaker.is_empty());
    last.remember_route("route-speaker", &setup, &fallback);
    last.remember_route("processing", &setup, &fallback);
    assert_eq!(last.routes.camera, routes.camera);
    assert!(last.routes.speaker.is_empty());
    setup.camera_missing = false;
    last.remember(&setup, none, routes);
    assert!(last.initial(both) == none);
}

#[test]
fn muted_tiles_follow_the_session_and_drop_replaced_video() {
    let peer = |id: &str, mic| ParticipantStatus {
        raised: false,
        reaction: String::new(),
        screen: false,
        id: id.into(),
        name: "Same name".into(),
        devices: Devices { mic, camera: true },
        connecting: false,
    };
    let tiles = VecModel::default();
    let first = [peer("b", true)];
    update_tiles(&tiles, &[], &first);
    let frames = Frames::default();
    let enqueue = || frames.put("b".into(), slint::SharedPixelBuffer::new(1, 1));
    enqueue();
    update_frames(&tiles, &first, &frames, false);

    let second = [peer("a", true), peer("b", false)];
    update_tiles(&tiles, &first, &second);
    assert_eq!(tiles.row_data(0).unwrap().frame.size().width, 0);
    assert_eq!(tiles.row_data(1).unwrap().frame.size().width, 1);
    assert!(tiles.row_data(1).unwrap().muted);

    for (mini, connecting, camera) in [(false, true, true), (true, false, false)] {
        let mut paused = [peer("b", false)];
        paused[0].connecting = connecting;
        paused[0].devices.camera = camera;
        enqueue();
        update_tiles(&tiles, &second, &paused);
        update_frames(&tiles, &paused, &frames, mini);
        assert_eq!(tiles.row_data(0).unwrap().frame.size().width, 0);
        update_tiles(&tiles, &paused, &second);
        update_frames(&tiles, &second, &frames, false);
        assert_eq!(tiles.row_data(1).unwrap().frame.size().width, 0);
    }

    let mut sharing = [peer("b", false)];
    sharing[0].screen = true;
    update_tiles(&tiles, &second, &sharing);
    enqueue();
    update_frames(&tiles, &sharing, &frames, true);
    assert_eq!(tiles.row_data(0).unwrap().frame.size().width, 0);
    update_frames(&tiles, &sharing, &frames, false);
    assert_eq!(tiles.row_data(0).unwrap().frame.size().width, 1);
}
