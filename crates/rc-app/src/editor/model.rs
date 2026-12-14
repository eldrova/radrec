//! The editor's pure logic: frame lookup, key-frame snapping, the selection, time and size
//! texts and the output file name. No window, no decoder: everything here is unit-tested.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::backend::MediaIndex;

/// Highest number tried for `<stem> (trimmed N).mp4` before giving up.
const MAX_NAME_NUMBER: u32 = 999;
/// Suffix of a trimmed copy's file stem.
const TRIMMED: &str = "trimmed";

/// The frames of one file, as the timeline needs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frames {
    starts: Vec<Duration>,
    sizes: Vec<u32>,
    /// Indices of the key frames, ascending. Never empty.
    keys: Vec<usize>,
    duration: Duration,
    /// File bytes that are not video samples (audio, headers), spread evenly over the duration
    /// for the size estimate.
    other_bytes: u64,
}

/// Why a file's frames cannot be edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    NoFrames,
    NoKeyFrame,
}

impl Frames {
    pub fn new(index: &MediaIndex) -> Result<Self, Unusable> {
        if index.frames.is_empty() {
            return Err(Unusable::NoFrames);
        }
        let keys: Vec<usize> = index
            .frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.sync)
            .map(|(i, _)| i)
            .collect();
        if keys.is_empty() {
            return Err(Unusable::NoKeyFrame);
        }
        let video: u64 = index.frames.iter().map(|f| u64::from(f.size)).sum();
        let last_start = index.frames.last().map(|f| f.start).unwrap_or_default();
        Ok(Self {
            starts: index.frames.iter().map(|f| f.start).collect(),
            sizes: index.frames.iter().map(|f| f.size).collect(),
            keys,
            duration: index.duration.max(last_start),
            other_bytes: if index.has_audio {
                index.file_size.saturating_sub(video)
            } else {
                0
            },
        })
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    pub fn last_index(&self) -> usize {
        self.len().saturating_sub(1)
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    pub fn keys(&self) -> &[usize] {
        &self.keys
    }

    /// When frame `i` starts to be shown (clamped to the last frame).
    pub fn start(&self, i: usize) -> Duration {
        self.starts
            .get(i.min(self.last_index()))
            .copied()
            .unwrap_or_default()
    }

    /// When frame `i` stops being shown: the next frame's start, or the end of the file.
    pub fn end(&self, i: usize) -> Duration {
        self.starts
            .get(i.saturating_add(1))
            .copied()
            .unwrap_or(self.duration)
    }

    /// The frame shown at time `t`.
    pub fn frame_at(&self, t: Duration) -> usize {
        // Index of the first frame that starts after `t`, minus one.
        self.starts.partition_point(|&s| s <= t).saturating_sub(1)
    }

    /// The key frame at or before frame `i` (the first key frame if there is none before it).
    pub fn key_at_or_before(&self, i: usize) -> usize {
        let n = self.keys.partition_point(|&k| k <= i);
        self.keys
            .get(n.saturating_sub(1))
            .copied()
            .unwrap_or_default()
    }

    /// The first key frame that is not before frame `i`.
    pub fn key_at_or_after(&self, i: usize) -> Option<usize> {
        self.keys
            .get(self.keys.partition_point(|&k| k < i))
            .copied()
    }

    /// The longest time from one key frame to the next (or to the end of the file).
    pub fn longest_key_distance(&self) -> Duration {
        let ends = self.keys.iter().skip(1).map(|&k| self.start(k));
        self.keys
            .iter()
            .map(|&k| self.start(k))
            .zip(ends.chain([self.duration()]))
            .map(|(from, to)| to.saturating_sub(from))
            .max()
            .unwrap_or_default()
    }

    pub fn is_key(&self, i: usize) -> bool {
        self.keys.binary_search(&i).is_ok()
    }

    /// The key frame nearest in time to `t` that is not after frame `limit`: the left grip's
    /// magnet. Ties go to the earlier key frame.
    #[cfg(test)]
    pub fn snap_start(&self, t: Duration, limit: usize) -> usize {
        self.snap_start_in(t, 0, limit)
    }

    /// [`snap_start`](Self::snap_start) among the key frames from frame `low` on. If there is
    /// none up to `limit`, the first one after it.
    pub fn snap_start_in(&self, t: Duration, low: usize, limit: usize) -> usize {
        let from = self.keys.partition_point(|&k| k < low);
        let to = self.keys.partition_point(|&k| k <= limit).max(from + 1);
        let allowed = self
            .keys
            .get(from..to.min(self.keys.len()))
            .filter(|keys| !keys.is_empty())
            .unwrap_or(&self.keys);
        let after = allowed.partition_point(|&k| self.start(k) <= t);
        let before = after.checked_sub(1).and_then(|i| allowed.get(i));
        let next = allowed.get(after);
        match (before, next) {
            (Some(&b), Some(&n)) => {
                if t.saturating_sub(self.start(b)) <= self.start(n).saturating_sub(t) {
                    b
                } else {
                    n
                }
            }
            (Some(&k), None) | (None, Some(&k)) => k,
            (None, None) => self.keys.first().copied().unwrap_or_default(),
        }
    }

    /// The key frame after `i` that is not after `limit`, or `i` if there is none.
    pub fn next_key(&self, i: usize, limit: usize) -> usize {
        let n = self.keys.partition_point(|&k| k <= i);
        match self.keys.get(n) {
            Some(&k) if k <= limit => k,
            _ => i,
        }
    }

    /// The key frame before `i`, or `i` if there is none.
    pub fn prev_key(&self, i: usize) -> usize {
        let n = self.keys.partition_point(|&k| k < i);
        n.checked_sub(1)
            .and_then(|n| self.keys.get(n))
            .copied()
            .unwrap_or(i)
    }

    /// Size of a trimmed copy of `sel`: its video samples plus its share of the rest.
    pub fn estimate_bytes(&self, sel: Selection) -> u64 {
        let video: u64 = self
            .sizes
            .get(sel.first..=sel.last.min(self.last_index()))
            .unwrap_or_default()
            .iter()
            .map(|&s| u64::from(s))
            .sum();
        let total = self.duration.as_nanos();
        let part = self.span(sel).as_nanos();
        let other = (u128::from(self.other_bytes) * part)
            .checked_div(total)
            .unwrap_or(0);
        video.saturating_add(u64::try_from(other).unwrap_or(u64::MAX))
    }

    /// How long the selection plays.
    pub fn span(&self, sel: Selection) -> Duration {
        self.end(sel.last).saturating_sub(self.start(sel.first))
    }

    /// The whole file, as a selection.
    pub fn all(&self) -> Selection {
        Selection {
            first: self.keys.first().copied().unwrap_or_default(),
            last: self.last_index(),
        }
    }
}

/// The frames that are kept: `first` is always a key frame, `first <= last`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub first: usize,
    pub last: usize,
}

impl Selection {
    pub(super) fn holds(self, frame: usize) -> bool {
        (self.first..=self.last).contains(&frame)
    }
}

/// How times are written: with hundredths for normal clips, without for files of an hour or
/// more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeStyle {
    /// `m:ss.cc`
    Short,
    /// `h:mm:ss`
    Long,
}

impl TimeStyle {
    pub fn for_duration(duration: Duration) -> Self {
        if duration >= Duration::from_secs(3600) {
            Self::Long
        } else {
            Self::Short
        }
    }
}

pub fn format_time(t: Duration, style: TimeStyle) -> String {
    let secs = t.as_secs();
    match style {
        TimeStyle::Short => {
            let centis = t.subsec_millis() / 10;
            format!("{}:{:02}.{centis:02}", secs / 60, secs % 60)
        }
        TimeStyle::Long => format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60),
    }
}

/// `about 12.3 MB` (decimal units, as Explorer's size column is not: it is an estimate).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 3] = [("GB", 1_000_000_000), ("MB", 1_000_000), ("KB", 1_000)];
    for (unit, scale) in UNITS {
        if bytes >= scale {
            // Rounded to the nearest tenth.
            let tenths = bytes.saturating_mul(10).saturating_add(scale / 2) / scale;
            return if tenths >= 1000 {
                format!("about {} {unit}", tenths / 10)
            } else {
                format!("about {}.{} {unit}", tenths / 10, tenths % 10)
            };
        }
    }
    format!("about {bytes} bytes")
}

/// The stem without an earlier ` (<tag>)` / ` (<tag> N)`, so trimming a trimmed copy counts on
/// instead of stacking suffixes.
pub fn base_stem<'a>(stem: &'a str, tag: &str) -> &'a str {
    let Some(rest) = stem.strip_suffix(')') else {
        return stem;
    };
    let Some(open) = rest.rfind(" (") else {
        return stem;
    };
    let (base, inner) = rest.split_at(open);
    let inner = inner.trim_start_matches(" (");
    let numbered = inner
        .strip_prefix(tag)
        .is_some_and(|n| n.is_empty() || n.strip_prefix(' ').is_some_and(is_number));
    if numbered && !base.is_empty() {
        base
    } else {
        stem
    }
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `<stem> (trimmed).mp4` next to `source`, or `(trimmed 2)`, `(trimmed 3)`, … if that name is
/// taken. `None` if every name up to [`MAX_NAME_NUMBER`] is taken.
pub fn output_path(source: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    tagged_path(source, TRIMMED, exists)
}

/// `<stem> (<tag>).mp4` next to `source`, or `(<tag> 2)`, `(<tag> 3)`, … if that name is taken.
pub fn tagged_path(source: &Path, tag: &str, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let dir = source.parent().unwrap_or_else(|| Path::new(""));
    let stem = source.file_stem()?.to_string_lossy();
    let base = base_stem(&stem, tag);
    (1..=MAX_NAME_NUMBER)
        .map(|n| {
            let name = if n == 1 {
                format!("{base} ({tag}).mp4")
            } else {
                format!("{base} ({tag} {n}).mp4")
            };
            dir.join(name)
        })
        .find(|p| p != source && !exists(p))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use rc_mux::FrameInfo;

    /// `n` frames at 60 fps with a key frame every `gop` frames, 1000 bytes each.
    pub fn index(n: usize, gop: usize) -> MediaIndex {
        let frames = (0..n)
            .map(|i| FrameInfo {
                start: Duration::from_micros(u64::try_from(i).unwrap() * 1_000_000 / 60),
                sync: i % gop == 0,
                size: 1000,
            })
            .collect();
        MediaIndex {
            width: 2560,
            height: 1440,
            frames,
            duration: Duration::from_micros(u64::try_from(n).unwrap() * 1_000_000 / 60),
            has_audio: true,
            file_size: u64::try_from(n).unwrap() * 1000 + 600_000,
        }
    }

    pub fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn frames_are_found_by_time() {
        let f = Frames::new(&index(600, 120)).unwrap();
        assert_eq!(f.len(), 600);
        assert_eq!(f.frame_at(Duration::ZERO), 0);
        assert_eq!(f.frame_at(ms(16)), 0);
        assert_eq!(f.frame_at(ms(17)), 1);
        assert_eq!(f.frame_at(ms(60_000)), 599);
        assert_eq!(f.end(599), f.duration());
        assert_eq!(f.start(10_000), f.start(599));
    }

    #[test]
    fn the_start_snaps_to_the_nearest_key_frame() {
        let f = Frames::new(&index(600, 120)).unwrap();
        // Key frames at 0, 2, 4, 6, 8 s.
        assert_eq!(f.snap_start(ms(900), 599), 0);
        assert_eq!(f.snap_start(ms(1100), 599), 120);
        assert_eq!(
            f.snap_start(ms(1000), 599),
            0,
            "a tie goes to the earlier one"
        );
        assert_eq!(f.snap_start(ms(9_900), 599), 480, "the last key frame");
        // Never past the end grip: the nearest key frame not after it.
        assert_eq!(f.snap_start(ms(5_000), 250), 240);
        assert_eq!(f.snap_start(ms(5_000), 10), 0);
        assert_eq!(f.key_at_or_before(359), 240);
        assert_eq!(f.key_at_or_before(360), 360);
    }

    #[test]
    fn the_start_can_be_kept_behind_a_frame() {
        let f = Frames::new(&index(600, 120)).unwrap();
        // Key frames at 0, 120, 240, 360, 480; nothing before frame 200.
        assert_eq!(f.snap_start_in(ms(900), 200, 599), 240);
        assert_eq!(f.snap_start_in(ms(5_100), 200, 599), 360);
        assert_eq!(f.snap_start_in(ms(9_900), 200, 300), 240);
        assert_eq!(f.snap_start_in(ms(900), 0, 599), f.snap_start(ms(900), 599));
        assert!(f.is_key(240) && !f.is_key(241));
        assert_eq!(f.key_at_or_after(0), Some(0));
        assert_eq!(f.key_at_or_after(241), Some(360));
        assert_eq!(f.key_at_or_after(481), None);
        assert_eq!(f.longest_key_distance(), ms(2_000));
    }

    #[test]
    fn key_frame_steps() {
        let f = Frames::new(&index(600, 120)).unwrap();
        assert_eq!(f.next_key(0, 599), 120);
        assert_eq!(f.next_key(120, 200), 120, "the next one is past the limit");
        assert_eq!(f.next_key(480, 599), 480);
        assert_eq!(f.prev_key(240), 120);
        assert_eq!(f.prev_key(250), 240);
        assert_eq!(f.prev_key(0), 0);
    }

    #[test]
    fn a_file_without_frames_or_key_frames_is_refused() {
        assert_eq!(Frames::new(&index(0, 1)), Err(Unusable::NoFrames));
        let mut no_keys = index(10, 1);
        for frame in &mut no_keys.frames {
            frame.sync = false;
        }
        assert_eq!(Frames::new(&no_keys), Err(Unusable::NoKeyFrame));
    }

    #[test]
    fn the_size_estimate_counts_frames_and_a_share_of_the_audio() {
        let f = Frames::new(&index(600, 120)).unwrap();
        let all = f.all();
        assert_eq!(
            all,
            Selection {
                first: 0,
                last: 599
            }
        );
        assert_eq!(f.estimate_bytes(all), 600 * 1000 + 600_000);
        // Half the frames, half the time: half the audio.
        let half = Selection {
            first: 0,
            last: 299,
        };
        assert_eq!(f.estimate_bytes(half), 300 * 1000 + 300_000);
        assert_eq!(f.span(half), f.start(300));
        // No audio: only the frames.
        let mut silent = index(600, 120);
        silent.has_audio = false;
        let f = Frames::new(&silent).unwrap();
        assert_eq!(f.estimate_bytes(half), 300 * 1000);
    }

    #[test]
    fn times_are_written_short_or_long() {
        assert_eq!(TimeStyle::for_duration(ms(3_599_999)), TimeStyle::Short);
        assert_eq!(TimeStyle::for_duration(ms(3_600_000)), TimeStyle::Long);
        assert_eq!(format_time(Duration::ZERO, TimeStyle::Short), "0:00.00");
        assert_eq!(format_time(ms(3_850), TimeStyle::Short), "0:03.85");
        assert_eq!(format_time(ms(83_016), TimeStyle::Short), "1:23.01");
        assert_eq!(format_time(ms(3_599_990), TimeStyle::Short), "59:59.99");
        assert_eq!(format_time(ms(3_723_500), TimeStyle::Long), "1:02:03");
        assert_eq!(format_time(ms(59_000), TimeStyle::Long), "0:00:59");
    }

    #[test]
    fn sizes_are_written_with_about() {
        assert_eq!(format_size(512), "about 512 bytes");
        assert_eq!(format_size(48_200_000), "about 48.2 MB");
        assert_eq!(format_size(123_456_789), "about 123 MB");
        assert_eq!(format_size(4_400_000_000), "about 4.4 GB");
        assert_eq!(format_size(1_500), "about 1.5 KB");
        assert_eq!(format_size(1_880_744), "about 1.9 MB");
    }

    #[test]
    fn the_output_name_never_takes_an_existing_file() {
        let src = Path::new(r"D:\Clips\Game 2026-12-12 10-00-00.mp4");
        let none = |_: &Path| false;
        assert_eq!(
            output_path(src, none).unwrap(),
            Path::new(r"D:\Clips\Game 2026-12-12 10-00-00 (trimmed).mp4")
        );
        let taken = |p: &Path| p.to_string_lossy().ends_with("(trimmed).mp4");
        assert_eq!(
            output_path(src, taken).unwrap(),
            Path::new(r"D:\Clips\Game 2026-12-12 10-00-00 (trimmed 2).mp4")
        );
        let two_taken = |p: &Path| {
            let s = p.to_string_lossy();
            s.ends_with("(trimmed).mp4") || s.ends_with("(trimmed 2).mp4")
        };
        assert!(
            output_path(src, two_taken)
                .unwrap()
                .ends_with("Game 2026-12-12 10-00-00 (trimmed 3).mp4")
        );
        assert_eq!(output_path(src, |_| true), None);
    }

    #[test]
    fn trimming_a_trimmed_copy_counts_on() {
        let none = |_: &Path| false;
        let named = |s: &str| {
            output_path(Path::new(s), none)
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        // The source itself is "(trimmed).mp4": its own name is skipped.
        assert_eq!(named(r"C:\a\x (trimmed).mp4"), "x (trimmed 2).mp4");
        assert_eq!(named(r"C:\a\x (trimmed 4).mp4"), "x (trimmed).mp4");
        // Not a suffix of ours: kept as it is.
        assert_eq!(named(r"C:\a\x (2).mp4"), "x (2) (trimmed).mp4");
        assert_eq!(
            named(r"C:\a\x (trimmed a).mp4"),
            "x (trimmed a) (trimmed).mp4"
        );
        assert_eq!(named(r"C:\a\(trimmed).mp4"), "(trimmed) (trimmed).mp4");
    }
}
