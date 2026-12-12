//! Short feedback sounds, synthesised once and played asynchronously with `PlaySoundW` from
//! memory. `PlaySound` uses the shared-mode audio engine (no exclusive mode, no focus change),
//! so it cannot glitch a game.
//!
//! These sounds come out of the default output device, so they are recorded whenever all
//! system audio is recorded. [`crate::feedback`] decides when a sound may be played.
#![expect(unsafe_code, reason = "PlaySoundW FFI")]

use std::sync::OnceLock;

use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    ClipSaved,
    /// A clip was saved, but the game's picture was missing from it (see
    /// [`crate::engine::Picture`]): falling notes instead of the rising "saved" pair.
    ClipSavedWithoutPicture,
    RecordingStarted,
    RecordingStopped,
}

const ALL: [Cue; 4] = [
    Cue::ClipSaved,
    Cue::ClipSavedWithoutPicture,
    Cue::RecordingStarted,
    Cue::RecordingStopped,
];

const SAMPLE_RATE: u32 = 48_000;

/// Notes as (frequency Hz, duration ms).
fn notes(cue: Cue) -> &'static [(f32, u32)] {
    match cue {
        Cue::ClipSaved => &[(1046.5, 60), (1568.0, 90)],
        Cue::ClipSavedWithoutPicture => &[(659.3, 60), (523.3, 60), (392.0, 110)],
        Cue::RecordingStarted => &[(784.0, 70), (1174.7, 110)],
        Cue::RecordingStopped => &[(1174.7, 70), (784.0, 110)],
    }
}

/// Builds a 16-bit mono PCM WAV file in memory: soft sine notes with short fades, quiet.
pub fn synthesize(cue: Cue) -> Vec<u8> {
    let mut samples: Vec<i16> = Vec::new();
    for &(freq, ms) in notes(cue) {
        let n = SAMPLE_RATE / 1000 * ms;
        let fade = SAMPLE_RATE / 1000 * 6;
        for i in 0..n {
            let t = f64::from(i) / f64::from(SAMPLE_RATE);
            let env_in = (f64::from(i) / f64::from(fade)).min(1.0);
            let env_out = (f64::from(n - i) / f64::from(fade * 4)).min(1.0);
            let v =
                (2.0 * std::f64::consts::PI * f64::from(freq) * t).sin() * 0.22 * env_in * env_out;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "|v| <= 0.22, scaled sample fits i16"
            )]
            samples.push((v * f64::from(i16::MAX)) as i16);
        }
    }
    let data_len = u32::try_from(samples.len() * 2).unwrap_or(0);
    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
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
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

static SOUNDS: OnceLock<[Vec<u8>; 4]> = OnceLock::new();

/// Plays a cue without blocking. The WAV buffers live in a static, as `SND_MEMORY | SND_ASYNC`
/// requires the memory to stay valid while the sound plays.
pub fn play(cue: Cue) {
    // In the order of `ALL`, which the match below follows.
    let sounds = SOUNDS.get_or_init(|| ALL.map(synthesize));
    let wav = match cue {
        Cue::ClipSaved => &sounds[0],
        Cue::ClipSavedWithoutPicture => &sounds[1],
        Cue::RecordingStarted => &sounds[2],
        Cue::RecordingStopped => &sounds[3],
    };
    // SAFETY: with SND_MEMORY the "name" argument is a pointer to a complete in-memory WAV image.
    // `wav` is in a process-lifetime static, so it outlives the asynchronous playback.
    let ok = unsafe {
        PlaySoundW(
            PCWSTR(wav.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        )
    };
    if !ok.as_bool() {
        tracing::warn!(?cue, "PlaySoundW failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_consistent() {
        for cue in ALL {
            let wav = synthesize(cue);
            assert_eq!(&wav[0..4], b"RIFF");
            let riff_len = u32::from_le_bytes(wav[4..8].try_into().unwrap());
            assert_eq!(riff_len as usize, wav.len() - 8);
            let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap());
            assert_eq!(data_len as usize, wav.len() - 44);
            // Short: well under 250 ms.
            assert!(data_len < 48_000 * 2 / 4);
        }
    }
}
