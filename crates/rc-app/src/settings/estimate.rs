//! What a quality level costs in memory and on disk, for the settings window's captions and
//! warnings. The rates are averages measured on a Cyberpunk 2077 benchmark reference
//! (2560x1440, 60 fps); fast games such as racing games can need up to four times as much
//! (Extreme reached 298 Mbit/s on a scene of Forza Horizon 6, 2026-12-13).

use crate::config::Quality;

/// The AAC track's rate, in Mbit/s.
const AUDIO_MBPS: f64 = 0.192;

/// Average video bit rate of a level, in Mbit/s, measured on the Cyberpunk reference: Low,
/// Medium, High on 2026-12-12; Ultra and Extreme encoded from the same kind of 55 s reference
/// on 2026-12-13 (High measured 20.1 there).
pub fn video_mbps(quality: Quality) -> f64 {
    match quality {
        Quality::Low => 8.8,
        Quality::Medium => 12.5,
        Quality::High => 20.7,
        Quality::Ultra => 37.8,
        Quality::Extreme => 70.2,
    }
}

/// Bytes per second of a clip or recording (video and sound).
pub fn bytes_per_second(quality: Quality) -> f64 {
    (video_mbps(quality) + AUDIO_MBPS) * 1e6 / 8.0
}

/// Megabytes (10^6 bytes) of `seconds` of video.
pub fn megabytes(quality: Quality, seconds: u32) -> f64 {
    bytes_per_second(quality) * f64::from(seconds) / 1e6
}

/// Gigabytes (10^9 bytes) per hour of recording.
pub fn gigabytes_per_hour(quality: Quality) -> f64 {
    bytes_per_second(quality) * 3600.0 / 1e9
}

/// Seconds of replay that fit in `memory_gb` GiB at this level.
pub fn seconds_in_memory(quality: Quality, memory_gb: u32) -> u32 {
    let bytes = f64::from(memory_gb) * f64::from(1u32 << 30);
    let seconds = (bytes / bytes_per_second(quality)).floor();
    if seconds >= f64::from(u32::MAX) {
        u32::MAX
    } else if seconds <= 0.0 {
        0
    } else {
        // In range and whole: the checks above.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a whole, non-negative number below u32::MAX"
        )]
        let whole = seconds as u32;
        whole
    }
}

/// `Some(seconds that fit)` when a replay of `replay_seconds` does not fit in the memory limit,
/// so clips will be shorter than the clip length.
pub fn replay_shortfall(quality: Quality, replay_seconds: u32, memory_gb: u32) -> Option<u32> {
    let fits = seconds_in_memory(quality, memory_gb);
    (fits < replay_seconds).then_some(fits)
}

/// `90 s`, `2 min`, `2.5 min`, `1 h 10 min`.
pub fn duration_text(seconds: u32) -> String {
    match seconds {
        0..120 => format!("{seconds} s"),
        120..3600 => {
            let tenths = seconds * 10 / 60;
            if tenths.is_multiple_of(10) {
                format!("{} min", tenths / 10)
            } else {
                format!("{}.{} min", tenths / 10, tenths % 10)
            }
        }
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// `48 MB`, `1.9 GB`.
pub fn size_text(megabytes: f64) -> String {
    if megabytes < 1000.0 {
        format!("{megabytes:.0} MB")
    } else {
        format!("{:.1} GB", megabytes / 1000.0)
    }
}

/// The caption under the quality buttons.
pub fn caption(quality: Quality) -> String {
    let lead = match quality {
        Quality::Low => "Small files",
        Quality::Medium => "Recommended",
        Quality::High => "Best picture for its size",
        Quality::Ultra => "Picture first",
        Quality::Extreme => "Close to the source",
    };
    format!(
        "{lead}: about {} Mbit/s, {} per 30 sec clip.",
        rate_text(video_mbps(quality)),
        size_text(megabytes(quality, 30))
    )
}

/// The yellow warning for the levels with large files, or `None`.
pub fn size_warning(quality: Quality) -> Option<String> {
    (quality == Quality::Extreme).then(|| {
        format!(
            "Large files: about {} per minute, {:.0} GB per hour of recording. Fast games such as \
             racing games can need up to four times that.",
            size_text(megabytes(quality, 60)),
            gigabytes_per_hour(quality)
        )
    })
}

/// The warning when the clip length does not fit in the replay buffer's memory limit.
pub fn memory_warning(quality: Quality, replay_seconds: u32, memory_gb: u32) -> Option<String> {
    replay_shortfall(quality, replay_seconds, memory_gb).map(|fits| {
        format!(
            "At {} quality, {memory_gb} GB holds only about {} of replay, so clips will be \
             shorter than {}. Raise the memory limit or shorten the clip length.",
            quality.label(),
            duration_text(fits),
            duration_text(replay_seconds)
        )
    })
}

/// How much of the replay the memory limit holds, for the line under the limit's buttons.
pub fn memory_note(quality: Quality, replay_seconds: u32, memory_gb: u32) -> String {
    format!(
        "A {} replay at {} quality takes about {} of memory; {memory_gb} GB holds about {}.",
        duration_text(replay_seconds),
        quality.label(),
        size_text(megabytes(quality, replay_seconds)),
        duration_text(seconds_in_memory(quality, memory_gb).min(359_999))
    )
}

fn rate_text(mbps: f64) -> String {
    if mbps < 20.0 {
        format!("{mbps:.1}")
    } else {
        format!("{mbps:.0}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_follow_the_rates() {
        // 12.5 + 0.192 Mbit/s for 30 s = 47.6 MB.
        assert_eq!(size_text(megabytes(Quality::Medium, 30)), "48 MB");
        assert_eq!(size_text(1900.0), "1.9 GB");
        let extreme = gigabytes_per_hour(Quality::Extreme);
        // 70.4 Mbit/s for an hour = 31.7 GB.
        assert!((31.0..32.0).contains(&extreme), "{extreme}");
    }

    #[test]
    fn the_memory_limit_bounds_the_replay() {
        // Medium: 4 GiB / 1.59 MB/s = about 2700 s.
        let medium = seconds_in_memory(Quality::Medium, 4);
        assert!((2600..2800).contains(&medium), "{medium}");
        assert_eq!(replay_shortfall(Quality::Medium, 300, 4), None);
        // Extreme: 2 GiB / 8.8 MB/s = about 244 s, less than a five-minute replay.
        let extreme = replay_shortfall(Quality::Extreme, 300, 2).unwrap();
        assert!((230..260).contains(&extreme), "{extreme}");
        assert!(
            memory_warning(Quality::Extreme, 300, 2)
                .unwrap()
                .contains("shorter than 5 min")
        );
        assert_eq!(replay_shortfall(Quality::Extreme, 300, 4), None);
        assert!(memory_warning(Quality::Medium, 300, 4).is_none());
    }

    #[test]
    fn only_the_large_levels_warn_about_size() {
        for quality in Quality::ALL {
            let warns = size_warning(quality).is_some();
            assert_eq!(warns, quality == Quality::Extreme);
        }
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_text(90), "90 s");
        assert_eq!(duration_text(120), "2 min");
        assert_eq!(duration_text(150), "2.5 min");
        assert_eq!(duration_text(4200), "1 h 10 min");
    }
}
