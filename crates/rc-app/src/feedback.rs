//! How the user is told that a clip was saved or a recording started or stopped.
//!
//! A confirmation sound played by this process comes out of the default output device. While
//! no game is running the audio stage records exactly that device, so the sound would be in
//! every later clip and in the recording it announces. While a game is running only the
//! game's process tree is recorded, and the sound is not part of it.
//!
//! So: a **sound** while the audio stage is capturing a game, and otherwise a small **notice**
//! window that the screen capture is told to leave out (see [`crate::notice`]).

use std::time::Duration;

use crate::engine::AudioCapture;
use crate::notice;
use crate::sound::{self, Cue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Sound,
    Notice,
}

/// The signal that cannot end up in what is being recorded.
pub fn choose(audio: AudioCapture) -> Signal {
    match audio {
        AudioCapture::Game => Signal::Sound,
        // System audio is (or may at any moment be) recorded.
        AudioCapture::System | AudioCapture::SystemFallback(_) | AudioCapture::Unavailable => {
            Signal::Notice
        }
    }
}

/// `RC_FEEDBACK=sound` or `=notice` (only in a `diagnostics` build) forces one signal. Only for
/// the measurements that prove the rule above is needed (a forced sound in desktop mode is
/// audible in the next clip).
fn forced() -> Option<Signal> {
    #[cfg(feature = "diagnostics")]
    {
        match std::env::var("RC_FEEDBACK").ok()?.as_str() {
            "sound" => Some(Signal::Sound),
            "notice" => Some(Signal::Notice),
            _ => None,
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        None
    }
}

fn notice_text(cue: Cue) -> &'static str {
    match cue {
        Cue::ClipSaved => "Clip saved",
        Cue::ClipSavedWithoutPicture => "Clip saved, without the game's picture",
        Cue::RecordingStarted => "Recording started",
        Cue::RecordingStopped => "Recording stopped",
        Cue::ScreenshotSaved => "Screenshot saved",
    }
}

/// Gives the feedback for `cue`, given what the audio stage is recording right now. `volume` is
/// the sound's loudness in percent.
pub fn give(cue: Cue, audio: AudioCapture, volume: u8) {
    let signal = forced().unwrap_or_else(|| choose(audio));
    tracing::info!(?cue, ?audio, ?signal, "feedback");
    match signal {
        Signal::Sound => sound::play(cue, volume),
        Signal::Notice => notice::show(notice_text(cue)),
    }
}

/// A recording's length as `m:ss`, from an hour on `h:mm:ss`.
pub fn clock_text(elapsed: Duration) -> String {
    let s = elapsed.as_secs();
    if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
    }
}

/// How long until the next reminder of a recording that has run for `elapsed`: reminders fall
/// on whole multiples of `interval`. One due in under two seconds counts as the one being shown
/// now (the timer that asks may be a moment early).
pub fn next_reminder(elapsed: Duration, interval: Duration) -> Duration {
    let interval_ms = interval.as_millis().max(1);
    let into = u64::try_from(elapsed.as_millis() % interval_ms).unwrap_or(0);
    let left = interval.saturating_sub(Duration::from_millis(into));
    if left < Duration::from_secs(2) {
        left + interval
    } else {
        left
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::AudioFallback;

    #[test]
    fn elapsed_time_reads_like_a_clock() {
        let text = |s| clock_text(Duration::from_secs(s));
        assert_eq!(text(5), "0:05");
        assert_eq!(text(125), "2:05");
        assert_eq!(text(3725), "1:02:05");
    }

    #[test]
    fn reminders_fall_on_multiples_of_the_interval() {
        let (ms, half_hour) = (Duration::from_millis, Duration::from_secs(1800));
        assert_eq!(next_reminder(Duration::ZERO, half_hour), half_hour);
        assert_eq!(next_reminder(ms(600_000), half_hour), ms(1_200_000));
        // The timer fired a moment early or late: the next one is a whole interval away.
        assert_eq!(next_reminder(ms(1_799_990), half_hour), ms(1_800_010));
        assert_eq!(next_reminder(ms(1_800_200), half_hour), ms(1_799_800));
    }

    #[test]
    fn a_sound_is_only_played_when_it_cannot_be_recorded() {
        assert_eq!(choose(AudioCapture::Game), Signal::Sound);
        for audio in [
            AudioCapture::System,
            AudioCapture::SystemFallback(AudioFallback::CaptureFailed),
            AudioCapture::SystemFallback(AudioFallback::ProcessExited),
            AudioCapture::Unavailable,
        ] {
            assert_eq!(choose(audio), Signal::Notice, "{audio:?}");
        }
    }

    #[test]
    fn every_cue_has_a_notice_text() {
        for cue in [
            Cue::ClipSaved,
            Cue::ClipSavedWithoutPicture,
            Cue::RecordingStarted,
            Cue::RecordingStopped,
            Cue::ScreenshotSaved,
        ] {
            assert!(!notice_text(cue).is_empty());
        }
    }
}
