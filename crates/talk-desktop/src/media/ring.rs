//! Incoming calls use the selected output only. Outgoing ringback goes into
//! the local render mixer, upstream of the echo probe and outside the send path.
use super::*;
use std::time::Instant;

// Start and duration in milliseconds, then pitch in Hz. Leave space
// between notes so the oscillator changes pitch while silent.
type Note = (u64, u64, f64);
const INCOMING: &[Note] = &[(0, 210, 659.), (260, 210, 784.), (520, 430, 988.)];
// Let the call mixer start before the first note.
const OUTGOING: &[Note] = &[(160, 370, 392.), (640, 480, 494.)];
const ENDED: &[Note] = &[(0, 155, 659.), (190, 235, 440.)];

fn pulse(notes: &[Note], ms: u64) -> (f64, f64) {
    let ms = ms % 3000;
    for &(start, length, hz) in notes {
        if (start..start + length).contains(&ms) {
            let t = (ms - start) as f64;
            let attack = (t / 40.).min(1.);
            let release = 1. - t / length as f64;
            return (hz, attack * release * release);
        }
    }
    (0., 0.)
}

fn play_note(source: &gst::Element, notes: &[Note], ms: u64, gain: f64) {
    let (hz, level) = pulse(notes, ms);
    if level > 0. {
        source.set_property("freq", hz);
    }
    source.set_property("volume", level * gain);
}

pub fn incoming(device: &str, tx: &watch::Sender<preview::Reading>) -> Result<()> {
    play(device, tx, INCOMING, 30_000)
}

pub fn ended(device: &str, tx: &watch::Sender<preview::Reading>) -> Result<()> {
    play(device, tx, ENDED, 550)
}

fn play(
    device: &str,
    tx: &watch::Sender<preview::Reading>,
    notes: &[Note],
    duration: u64,
) -> Result<()> {
    let pipe = Pipeline::new(
        "audiotestsrc name=bell is-live=true volume=0 samplesperbuffer=480 ! audioconvert ! audioresample name=out",
    )?;
    if tx.is_closed() {
        return Ok(());
    }
    #[cfg(not(target_os = "android"))]
    let output = speaker(&pipe.0, device)?;
    #[cfg(target_os = "android")]
    let output = add_output(&pipe.0, device, |_| {
        if SYNTHETIC {
            audio_sink("", true)
        } else {
            "openslessink name=speaker stream-type=ring provide-clock=false".into()
        }
    })?;
    pipe.0
        .by_name("out")
        .ok_or(OUTPUT)?
        .link(&output)
        .map_err(|_| OUTPUT)?;
    let bell = pipe.0.by_name("bell").ok_or(OUTPUT)?;
    if tx.is_closed() {
        return Ok(());
    }
    pipe.0.set_state(State::Playing).map_err(|_| OUTPUT)?;
    let start = Instant::now();
    while !tx.is_closed() {
        let ms = start.elapsed().as_millis() as u64;
        if ms >= duration {
            break;
        }
        pipe.check()?;
        play_note(&bell, notes, ms, 0.28);
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub(super) fn ringback(output: &gst::Element, start: Instant) {
    play_note(output, OUTGOING, start.elapsed().as_millis() as u64, 0.14);
}

#[test]
fn cadences_have_silent_gaps() {
    for (notes, first) in [(INCOMING, 100), (OUTGOING, 260), (ENDED, 100)] {
        assert_eq!(pulse(notes, 0).1, 0.);
        assert!(pulse(notes, first).1 > 0.);
        assert_eq!(pulse(notes, 1400).1, 0.);
        assert_eq!(pulse(notes, first + 3000), pulse(notes, first));
    }
    assert_eq!(pulse(INCOMING, 240).1, 0.);
    assert!(pulse(INCOMING, 350).1 > 0. && pulse(INCOMING, 620).1 > 0.);
    assert_eq!(pulse(OUTGOING, 100).1, 0.);
    assert_eq!(pulse(OUTGOING, 580).1, 0.);
    assert!(pulse(OUTGOING, 740).1 > 0.);
    assert!(pulse(ENDED, 250).1 > 0.);
    assert_eq!(pulse(ENDED, 500).1, 0.);
}
