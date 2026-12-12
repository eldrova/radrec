//! Short feedback sounds, synthesised at the chosen volume and played with `PlaySoundW` from
//! memory on one sound thread, which owns the buffer and waits for each sound to end. Callers
//! never block. `PlaySound` uses the shared-mode audio engine (no exclusive mode, no focus
//! change), so it cannot glitch a game.
//!
//! These sounds come out of the default output device, so they are recorded whenever all
//! system audio is recorded. [`crate::feedback`] decides when a sound may be played.
#![expect(unsafe_code, reason = "PlaySoundW FFI")]

use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};

use windows::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC};
use windows::core::PCWSTR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    ClipSaved,
    /// A clip was saved, but the game's picture was missing from it (see
    /// [`crate::engine::Picture`]): falling notes instead of the rising "saved" pair.
    ClipSavedWithoutPicture,
    RecordingStarted,
    RecordingStopped,
    /// A screenshot was saved: one short, bright tick.
    ScreenshotSaved,
}

const SAMPLE_RATE: u32 = 48_000;

/// Notes as (frequency Hz, duration ms).
fn notes(cue: Cue) -> &'static [(f32, u32)] {
    match cue {
        Cue::ClipSaved => &[(1046.5, 60), (1568.0, 90)],
        Cue::ClipSavedWithoutPicture => &[(659.3, 60), (523.3, 60), (392.0, 110)],
        Cue::RecordingStarted => &[(784.0, 70), (1174.7, 110)],
        Cue::RecordingStopped => &[(1174.7, 70), (784.0, 110)],
        Cue::ScreenshotSaved => &[(1975.5, 45)],
    }
}

/// Peak amplitude at the default volume (50 %), the level the sounds always had.
const DEFAULT_AMPLITUDE: f64 = 0.22;

/// Peak amplitude for a volume in percent: linear, 0 is silent, 100 is twice the default
/// (0.44, far from clipping). Values above 100 count as 100.
fn amplitude(volume: u8) -> f64 {
    let volume = volume.min(crate::config::MAX_FEEDBACK_VOLUME);
    DEFAULT_AMPLITUDE * f64::from(volume) / f64::from(crate::config::DEFAULT_FEEDBACK_VOLUME)
}

/// Writes a 16-bit mono PCM WAV file into `wav` (cleared first): soft sine notes with short
/// fades.
pub fn synthesize_into(wav: &mut Vec<u8>, cue: Cue, volume: u8) {
    let peak = amplitude(volume);
    let sample_count: u32 = notes(cue)
        .iter()
        .map(|&(_, ms)| SAMPLE_RATE / 1000 * ms)
        .sum();
    let data_len = sample_count * 2;
    wav.clear();
    wav.reserve(44 + usize::try_from(data_len).unwrap_or(0));
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for &(freq, ms) in notes(cue) {
        let n = SAMPLE_RATE / 1000 * ms;
        let fade = SAMPLE_RATE / 1000 * 6;
        for i in 0..n {
            let t = f64::from(i) / f64::from(SAMPLE_RATE);
            let env_in = (f64::from(i) / f64::from(fade)).min(1.0);
            let env_out = (f64::from(n - i) / f64::from(fade * 4)).min(1.0);
            let v =
                (2.0 * std::f64::consts::PI * f64::from(freq) * t).sin() * peak * env_in * env_out;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "|v| <= 0.44 (volume capped at 100 %), so the scaled sample fits i16"
            )]
            let sample = (v * f64::from(i16::MAX)) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
    }
}

/// A sound to play: which cue, at what volume in percent.
type Request = (Cue, u8);

static PLAYER: OnceLock<Option<SyncSender<Request>>> = OnceLock::new();

/// Plays requests one after the other. The buffer is only rewritten between two `PlaySoundW`
/// calls, each of which returns when its sound has ended.
fn player(requests: &Receiver<Request>) {
    let mut wav = Vec::new();
    while let Ok((cue, volume)) = requests.recv() {
        synthesize_into(&mut wav, cue, volume);
        // SAFETY: with SND_MEMORY the "name" argument points to a complete in-memory WAV
        // image. With SND_SYNC the call returns only after playback ends, and `wav` is neither
        // changed nor freed before it returns.
        let ok = unsafe {
            PlaySoundW(
                PCWSTR(wav.as_ptr().cast()),
                None,
                SND_MEMORY | SND_SYNC | SND_NODEFAULT,
            )
        };
        if !ok.as_bool() {
            tracing::warn!(?cue, "PlaySoundW failed");
        }
    }
}

/// Plays a cue at `volume` percent without blocking. A sound asked for while two are already
/// waiting is dropped.
pub fn play(cue: Cue, volume: u8) {
    let sender = PLAYER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(2);
        match std::thread::Builder::new()
            .name("rc-sound".into())
            .spawn(move || player(&rx))
        {
            Ok(_) => Some(tx),
            Err(error) => {
                tracing::error!(%error, "sound thread could not start");
                None
            }
        }
    });
    match sender.as_ref().map(|tx| tx.try_send((cue, volume))) {
        Some(Ok(())) => {}
        Some(Err(TrySendError::Full(_))) => tracing::debug!(?cue, "sound dropped: two waiting"),
        Some(Err(TrySendError::Disconnected(_))) | None => {
            tracing::warn!(?cue, "no sound thread");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Cue; 5] = [
        Cue::ClipSaved,
        Cue::ClipSavedWithoutPicture,
        Cue::RecordingStarted,
        Cue::RecordingStopped,
        Cue::ScreenshotSaved,
    ];

    fn wav(cue: Cue, volume: u8) -> Vec<u8> {
        let mut wav = Vec::new();
        synthesize_into(&mut wav, cue, volume);
        wav
    }

    fn samples(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect()
    }

    #[test]
    fn wav_header_is_consistent() {
        for cue in ALL {
            let wav = wav(cue, 50);
            assert_eq!(&wav[0..4], b"RIFF");
            let riff_len = u32::from_le_bytes(wav[4..8].try_into().unwrap());
            assert_eq!(riff_len as usize, wav.len() - 8);
            let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap());
            assert_eq!(data_len as usize, wav.len() - 44);
            // Short: well under 250 ms.
            assert!(data_len < 48_000 * 2 / 4);
        }
    }

    #[test]
    fn the_default_volume_is_the_old_level() {
        // The sounds as they were before the volume setting: peak 0.22 of full scale.
        let s = samples(&wav(Cue::ClipSaved, crate::config::DEFAULT_FEEDBACK_VOLUME));
        let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
        // 0.22 * 32767 = 7208.7; the sine's sampled peak lands just below it.
        let expected = 7208;
        assert!(
            peak <= expected && peak > expected - 40,
            "{peak} vs {expected}"
        );
    }

    #[test]
    fn volume_scales_the_sound_and_never_clips() {
        let peak = |volume| {
            samples(&wav(Cue::ClipSaved, volume))
                .iter()
                .map(|v| v.unsigned_abs())
                .max()
                .unwrap()
        };
        assert_eq!(peak(0), 0);
        assert!(peak(25) < peak(50) && peak(50) < peak(100));
        assert!(f64::from(peak(100)) < 0.45 * f64::from(i16::MAX));
        // Out-of-range volumes are capped, not louder.
        assert_eq!(peak(255), peak(100));
        // The buffer is reused: writing a shorter sound leaves nothing of a longer one.
        let mut buffer = wav(Cue::ClipSavedWithoutPicture, 100);
        synthesize_into(&mut buffer, Cue::ClipSaved, 100);
        assert_eq!(buffer, wav(Cue::ClipSaved, 100));
    }
}
