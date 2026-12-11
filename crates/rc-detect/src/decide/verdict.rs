//! Why a qualifying process is, or is not yet, ready to be the game.

use std::fmt;
use std::time::Duration;

use super::{GPU_3D_LIGHT_THRESHOLD, GPU_3D_THRESHOLD};

/// Why a qualifying process is ready to be the game.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Proof {
    /// Strong evidence held long enough.
    Held,
    Gpu {
        mean_3d: f32,
        samples: usize,
    },
    Exclusive {
        mean_3d: f32,
        samples: usize,
    },
    FrontAndSound {
        mean_3d: f32,
        samples: usize,
    },
}

impl fmt::Display for Proof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Proof::Held => f.write_str("window covers the monitor"),
            Proof::Gpu { mean_3d, samples } => write!(
                f,
                "window covers the monitor and averaged {mean_3d:.0}% 3D GPU over {samples} samples"
            ),
            Proof::Exclusive { mean_3d, samples } => write!(
                f,
                "exclusive fullscreen and averaged {mean_3d:.1}% 3D GPU over {samples} samples"
            ),
            Proof::FrontAndSound { mean_3d, samples } => write!(
                f,
                "window covers the monitor in the foreground, plays sound and averaged {mean_3d:.1}% 3D GPU over {samples} samples"
            ),
        }
    }
}

/// Why a qualifying process is not ready yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Pending {
    NotQualifying,
    Hold {
        held: Duration,
        hold: Duration,
    },
    NoGpu {
        held: Duration,
        hold: Duration,
    },
    Video(f32),
    VideoTitle,
    Sampling {
        held: Duration,
        hold: Duration,
        mean_3d: f32,
        samples: usize,
    },
    Uncorroborated {
        mean_3d: f32,
        front: bool,
        sound: bool,
    },
    LowGpu(f32),
}

impl fmt::Display for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = Duration::as_secs_f32;
        match *self {
            Pending::NotQualifying => f.write_str("not qualifying"),
            Pending::Hold { held, hold } => {
                write!(f, "waiting {:.0}/{:.0} s", secs(&held), secs(&hold))
            }
            Pending::NoGpu { held, hold } => write!(
                f,
                "covers monitor {:.0}/{:.0} s, no GPU samples yet",
                secs(&held),
                secs(&hold)
            ),
            Pending::Video(video) => write!(
                f,
                "decoding video ({video:.1}% video engine), treated as a player"
            ),
            Pending::VideoTitle => {
                f.write_str("window title names a video file, treated as a player")
            }
            Pending::Sampling {
                held,
                hold,
                mean_3d,
                samples,
            } => write!(
                f,
                "covers monitor {:.0}/{:.0} s, 3D {mean_3d:.1}% over {samples} sample(s)",
                secs(&held),
                secs(&hold)
            ),
            Pending::Uncorroborated {
                mean_3d,
                front,
                sound,
            } => write!(
                f,
                "covers monitor, 3D {mean_3d:.1}% (< {GPU_3D_THRESHOLD}%) needs foreground ({}) and sound ({})",
                if front { "yes" } else { "no" },
                if sound { "yes" } else { "no" }
            ),
            Pending::LowGpu(mean_3d) => write!(
                f,
                "covers monitor but 3D only {mean_3d:.1}% (< {GPU_3D_LIGHT_THRESHOLD}%)"
            ),
        }
    }
}
