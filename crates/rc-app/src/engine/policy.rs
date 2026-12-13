//! The engine's decisions as pure functions: file names, where a clip is cut, what counts as a
//! hole in the timeline, when to retry and when to give up. Nothing here touches the clock, the
//! disk or a device, so all of it is unit-tested. (Which packets a recording takes is in
//! [`super::filter`].)

use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_audio::{AudioSource as CapturedSource, AudioStatus, Fallback};

use super::timeline::{FRAME_PTS, Timeline, video_to_audio};
use super::{AudioCapture, AudioFallback};

// ---------------------------------------------------------------------------------------------
// File names
// ---------------------------------------------------------------------------------------------

/// Name used in folder and file names when no game is running.
pub const DESKTOP_NAME: &str = "Desktop";
/// Name used when a game's title has no character a file name may contain.
const UNNAMED_GAME: &str = "Game";
/// Longest game name kept in a file name, in characters.
const MAX_NAME_CHARS: usize = 60;

/// A local wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

/// Makes a game title safe as part of a Windows file name: no reserved characters, no control
/// characters, no leading or trailing dots and spaces, bounded length.
pub fn sanitize_name(name: &str) -> String {
    let mut clean = String::with_capacity(name.len());
    let mut last_was_space = true;
    for c in name.chars() {
        let c = if c.is_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            ' '
        } else {
            c
        };
        if c.is_whitespace() {
            if !last_was_space {
                clean.push(' ');
            }
            last_was_space = true;
        } else {
            clean.push(c);
            last_was_space = false;
        }
    }
    let trimmed: String = clean
        .trim_matches(|c: char| c == ' ' || c == '.')
        .chars()
        .take(MAX_NAME_CHARS)
        .collect();
    let trimmed = trimmed.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() {
        UNNAMED_GAME.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Names Windows reserves for devices: no file or folder may be called that, with or without
/// an extension.
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Whether `name` is one of [`RESERVED_NAMES`], with or without an extension.
pub fn is_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or_default().trim_end();
    RESERVED_NAMES
        .iter()
        .any(|reserved| base.eq_ignore_ascii_case(reserved))
}

/// Whether files are sorted into a folder per game (and [`DESKTOP_NAME`] without a game).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameFolders {
    PerGame,
    Off,
}

/// The folder a file goes in: `base`, or the game's folder inside it.
pub fn output_dir(base: &Path, folders: GameFolders, game: Option<&str>) -> PathBuf {
    match folders {
        GameFolders::PerGame => base.join(game_folder(game)),
        GameFolders::Off => base.to_owned(),
    }
}

/// The name of the subfolder a clip or recording goes in, and the start of its file name: the
/// game's name made safe for a folder, or [`DESKTOP_NAME`] when no game is running.
pub fn game_folder(game: Option<&str>) -> String {
    let Some(game) = game else {
        return DESKTOP_NAME.to_owned();
    };
    let name = sanitize_name(game);
    if is_reserved_name(&name) {
        format!("{name} ({UNNAMED_GAME})")
    } else {
        name
    }
}

/// `dir\<stem>.<extension>`, or `dir\<stem> (2).<extension>` and so on: the first name for
/// which `taken` is false. `taken` must cover both files on disk and names promised to jobs
/// still running.
pub fn unique_path(
    dir: &Path,
    stem: &str,
    extension: &str,
    taken: impl Fn(&Path) -> bool,
) -> PathBuf {
    let first = dir.join(format!("{stem}.{extension}"));
    if !taken(&first) {
        return first;
    }
    (2u32..)
        .map(|n| dir.join(format!("{stem} ({n}).{extension}")))
        .find(|candidate| !taken(candidate))
        .unwrap_or(first)
}

// ---------------------------------------------------------------------------------------------
// Where a clip or a recording ends
// ---------------------------------------------------------------------------------------------

/// The last packets that belong to something that ends at a given instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut {
    /// `pts` of the last video frame included: the frame on screen at the instant.
    pub last_video_pts: i64,
    /// Audio sample position where that frame ends; audio is needed up to here.
    pub audio_end: i64,
}

impl Cut {
    /// The cut for the timeline position `stamp` (100 ns ticks, see [`Timeline::stamp`]).
    pub fn at(stamp: i64) -> Self {
        let last_video_pts = Timeline::video_frame_pts(stamp);
        Self {
            last_video_pts,
            audio_end: video_to_audio(last_video_pts + FRAME_PTS),
        }
    }

    /// Whether both tracks have been produced up to the cut. `audio_end` is `None` when no
    /// audio is being produced (nothing to wait for).
    pub fn reached(&self, newest_video_pts: Option<i64>, newest_audio_end: Option<i64>) -> bool {
        newest_video_pts.is_some_and(|pts| pts >= self.last_video_pts)
            && newest_audio_end.is_none_or(|end| end >= self.audio_end)
    }

    /// The instant the cut ends at, in the video timescale: the end of its last frame. This is
    /// what the replay buffer and the recording writer are told to end at.
    pub fn end_pts(&self) -> i64 {
        self.last_video_pts + FRAME_PTS
    }
}

/// The encoder hands a frame back at most this long after it was captured (two B-frames and
/// the encoder's own queue; measured 30 to 80 ms).
const VIDEO_DELIVERY: Duration = Duration::from_millis(100);
/// Allowance on top of the stages' own bounds before a clip is cut without waiting further.
const CLIP_WAIT_MARGIN: Duration = Duration::from_millis(250);

/// Longest wait, counted from the key press, for both tracks to reach the press time before a
/// clip is cut anyway. `audio_delivery` is the audio stage's own bound on how far behind real
/// time it delivers (`None` when it is not running).
pub fn clip_wait(audio_delivery: Option<Duration>) -> Duration {
    audio_delivery
        .unwrap_or_default()
        .max(VIDEO_DELIVERY)
        .saturating_add(CLIP_WAIT_MARGIN)
}

// ---------------------------------------------------------------------------------------------
// Holes in the timeline
// ---------------------------------------------------------------------------------------------

/// The longest pause the pipeline treats as one timeline.
///
/// A shorter pause (a device rebuild, a stalled thread) stays in the replay buffer and in a
/// recording as one long frame. A longer one (the machine slept, the process was frozen) is a
/// hole: the replay buffer starts again after it, so no clip spans it, and a recording ends
/// with the last frame before it. The replay buffer and the recording writer use the same
/// value for the same decision (`rc_replay::MAX_GAP`, `rc_mux::MAX_GAP`).
pub const TIMELINE_GAP: Duration = rc_replay::MAX_GAP;
/// [`TIMELINE_GAP`] in video `pts` units.
pub const TIMELINE_GAP_PTS: i64 = 300_000;

// ---------------------------------------------------------------------------------------------
// Frames that arrive late
// ---------------------------------------------------------------------------------------------

/// A slot delivered later than this is not encoded.
///
/// The capture stage hands out every slot it owes, at once, after a pause (device rebuild,
/// capture restart, a stalled thread). A few late repeats cost nothing and keep the cadence;
/// hundreds would flood the encoder with frames whose time has passed. Packet timestamps come
/// from the slot number, so skipping slots leaves a correctly timed gap.
pub const MAX_FRAME_LATENESS: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameAction {
    Encode,
    Skip,
    /// The slot is so late that the timeline has a hole (see [`TIMELINE_GAP`]): stop handing
    /// out the slots that were missed and start again at the present.
    Restart,
}

pub fn frame_action(lateness: Duration) -> FrameAction {
    if lateness > TIMELINE_GAP {
        FrameAction::Restart
    } else if lateness > MAX_FRAME_LATENESS {
        FrameAction::Skip
    } else {
        FrameAction::Encode
    }
}

// ---------------------------------------------------------------------------------------------
// Retrying
// ---------------------------------------------------------------------------------------------

/// Exponential back-off for rebuilding a failed stage: 250 ms doubling to 10 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    const FIRST: Duration = Duration::from_millis(250);
    const LONGEST: Duration = Duration::from_secs(10);

    pub const fn new() -> Self {
        Self { failures: 0 }
    }

    /// Records a failure and returns how long to wait before the next attempt.
    pub fn fail(&mut self) -> Duration {
        let delay = Self::FIRST
            .saturating_mul(1u32.checked_shl(self.failures).unwrap_or(u32::MAX))
            .min(Self::LONGEST);
        self.failures = self.failures.saturating_add(1);
        delay
    }

    /// Consecutive failures so far.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn succeed(&mut self) {
        self.failures = 0;
    }
}

/// How many identical events to log: the first, then one in `every`.
pub fn should_log(count: u64, every: u64) -> bool {
    count == 1 || (every > 0 && count.is_multiple_of(every))
}

/// Tracks a counter that should keep advancing (packets produced, frames served).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressWatch {
    value: u64,
    /// Time of the last advance, on any monotonic scale.
    changed_at: Duration,
}

impl ProgressWatch {
    pub const fn new(value: u64, now: Duration) -> Self {
        Self {
            value,
            changed_at: now,
        }
    }

    /// Feeds the current counter value and returns how long it has been stuck.
    pub fn observe(&mut self, value: u64, now: Duration) -> Duration {
        if value != self.value {
            self.value = value;
            self.changed_at = now;
        }
        now.saturating_sub(self.changed_at)
    }

    /// Starts the measurement again at `now`: the watcher itself was not looking for a while
    /// (the machine slept, the process was frozen), so what it saw before proves nothing.
    pub fn rearm(&mut self, now: Duration) {
        self.changed_at = now;
    }
}

/// Audio that produces no packet for this long is considered dead and restarted. The stage
/// emits about 47 packets a second, silence included.
pub const AUDIO_STALL: Duration = Duration::from_secs(2);
/// A video thread that serves no frame slot for this long is reported to the user.
pub const VIDEO_STALL: Duration = Duration::from_secs(5);
/// A watcher that did not run for this long was itself suspended; see [`ProgressWatch::rearm`].
pub const WATCHER_SUSPENDED: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------------------------
// Disk space
// ---------------------------------------------------------------------------------------------

const MIB: u64 = 1024 * 1024;
/// A recording is not started with less free space than this.
pub const MIN_FREE_TO_START: u64 = 2048 * MIB;
/// A running recording is stopped when free space falls below this.
pub const MIN_FREE_WHILE_RECORDING: u64 = 512 * MIB;
/// Free space that must remain after a clip has been written.
pub const MIN_FREE_AFTER_CLIP: u64 = 64 * MIB;

/// `free` is `None` when the amount could not be read; that never blocks an operation.
pub fn can_start_recording(free: Option<u64>) -> bool {
    free.is_none_or(|bytes| bytes >= MIN_FREE_TO_START)
}

pub fn must_stop_recording(free: Option<u64>) -> bool {
    free.is_some_and(|bytes| bytes < MIN_FREE_WHILE_RECORDING)
}

pub fn clip_fits(free: Option<u64>, clip_bytes: u64) -> bool {
    free.is_none_or(|bytes| bytes >= clip_bytes.saturating_add(MIN_FREE_AFTER_CLIP))
}

// ---------------------------------------------------------------------------------------------
// Replay buffer sizing
// ---------------------------------------------------------------------------------------------

/// Extra video kept beyond the user's "last N seconds".
///
/// A clip is cut a moment after the key press (audio trails real time by the mixer latency, and
/// the worker waits for it), and by then the buffer has moved on. The margin keeps the group of
/// pictures that contains "press minus N" from being evicted in that time.
pub const REPLAY_MARGIN: Duration = Duration::from_secs(2);

pub fn replay_retention(replay_length: Duration) -> Duration {
    replay_length.saturating_add(REPLAY_MARGIN)
}

/// The replay buffer's byte cap: the memory limit the user chose. When the buffer would grow
/// past it, its oldest seconds go, so a clip can be shorter than the replay length (the settings
/// window says when that is to be expected). Never below 256 MiB.
pub fn replay_byte_cap(memory_limit: u64) -> u64 {
    memory_limit.max(256 * MIB)
}

// ---------------------------------------------------------------------------------------------
// What the audio stage reports
// ---------------------------------------------------------------------------------------------

/// Maps the audio stage's status (`None`: not running) to what the user is told.
pub fn audio_capture(status: Option<AudioStatus>) -> AudioCapture {
    let Some(status) = status else {
        return AudioCapture::Unavailable;
    };
    match (status.active, status.fallback) {
        (CapturedSource::Game { .. }, _) => AudioCapture::Game,
        (CapturedSource::System, Some(Fallback::GameExited { .. })) => {
            AudioCapture::SystemFallback(AudioFallback::ProcessExited)
        }
        (
            CapturedSource::System,
            Some(Fallback::GameCaptureFailed { .. } | Fallback::GameCaptureLost { .. }),
        ) => AudioCapture::SystemFallback(AudioFallback::CaptureFailed),
        (CapturedSource::System, None) => AudioCapture::System,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitised() {
        assert_eq!(sanitize_name("Half-Life 2"), "Half-Life 2");
        assert_eq!(
            sanitize_name("  Tom Clancy's: The <Division>  "),
            "Tom Clancy's The Division"
        );
        assert_eq!(sanitize_name("a/b\\c|d?e*f\"g"), "a b c d e f g");
        assert_eq!(sanitize_name("tab\there\nnewline"), "tab here newline");
        assert_eq!(sanitize_name("trailing dots..."), "trailing dots");
        assert_eq!(sanitize_name("..."), "Game");
        assert_eq!(sanitize_name(""), "Game");
        assert_eq!(sanitize_name("Çılgın Şöför™"), "Çılgın Şöför™");
        let long = "x".repeat(200);
        assert_eq!(sanitize_name(&long).chars().count(), 60);
        // Truncation must not leave a trailing space or dot behind.
        let awkward = format!("{} .tail", "y".repeat(59));
        assert_eq!(sanitize_name(&awkward), "y".repeat(59));
    }

    #[test]
    fn folders_are_named_after_the_game() {
        assert_eq!(game_folder(None), "Desktop");
        let base = Path::new(r"D:\Videos\Clips");
        assert_eq!(
            output_dir(base, GameFolders::PerGame, Some("Cyberpunk 2077")),
            base.join("Cyberpunk 2077")
        );
        assert_eq!(
            output_dir(base, GameFolders::PerGame, None),
            base.join("Desktop")
        );
        assert_eq!(
            output_dir(base, GameFolders::Off, Some("Cyberpunk 2077")),
            base
        );
        assert_eq!(game_folder(Some("Cyberpunk 2077")), "Cyberpunk 2077");
        assert_eq!(game_folder(Some("Tom: Clancy?")), "Tom Clancy");
        assert_eq!(game_folder(Some("???")), "Game");
        // Device names cannot be folders, not even with an extension.
        assert_eq!(game_folder(Some("CON")), "CON (Game)");
        assert_eq!(game_folder(Some("nul.txt")), "nul.txt (Game)");
        assert_eq!(game_folder(Some("Lpt9 ")), "Lpt9 (Game)");
        assert_eq!(game_folder(Some("Console")), "Console");
        assert_eq!(game_folder(Some("COM10")), "COM10");
    }

    #[test]
    fn existing_names_are_never_reused() {
        let dir = Path::new(r"D:\Clips");
        let none = unique_path(dir, "A 1", "mp4", |_| false);
        assert_eq!(none, dir.join("A 1.mp4"));
        let taken = [dir.join("A 1.mp4"), dir.join("A 1 (2).mp4")];
        let third = unique_path(dir, "A 1", "mp4", |p| taken.iter().any(|t| t == p));
        assert_eq!(third, dir.join("A 1 (3).mp4"));
        let shot = unique_path(dir, "A 1", "png", |p| taken.iter().any(|t| t == p));
        assert_eq!(shot, dir.join("A 1.png"));
    }

    #[test]
    fn the_cut_is_the_frame_on_screen() {
        // 2.5 frames after the epoch: frame 2 is on screen and ends at 3 frames = 2400 samples.
        let cut = Cut::at(416_666);
        assert_eq!(
            cut,
            Cut {
                last_video_pts: 2_000,
                audio_end: 2_400
            }
        );
        assert!(!cut.reached(Some(1_000), Some(4_800)));
        assert!(!cut.reached(Some(2_000), Some(2_399)));
        assert!(cut.reached(Some(2_000), Some(2_400)));
        assert!(
            cut.reached(Some(5_000), None),
            "no audio: nothing to wait for"
        );
        assert!(!cut.reached(None, None));
        assert_eq!(cut.end_pts(), 3_000);
    }

    #[test]
    fn a_clip_waits_for_the_slower_track() {
        // Video only: the encoder's delay plus the margin.
        assert_eq!(clip_wait(None), Duration::from_millis(350));
        // The audio stage's bound (11 232 frames, 234 ms) plus the margin.
        assert_eq!(
            clip_wait(Some(Duration::from_millis(234))),
            Duration::from_millis(484)
        );
        assert_eq!(
            clip_wait(Some(Duration::from_millis(20))),
            Duration::from_millis(350)
        );
    }

    #[test]
    fn the_gap_rule_is_the_same_everywhere() {
        use super::super::timeline::{VIDEO_TIMESCALE, duration_to_ticks, ticks_to_units};
        assert_eq!(TIMELINE_GAP, rc_mux::MAX_GAP);
        assert_eq!(
            TIMELINE_GAP_PTS,
            ticks_to_units(duration_to_ticks(TIMELINE_GAP), VIDEO_TIMESCALE)
        );
    }

    #[test]
    fn late_frames_are_skipped_not_encoded() {
        assert_eq!(frame_action(Duration::ZERO), FrameAction::Encode);
        assert_eq!(frame_action(Duration::from_millis(40)), FrameAction::Encode);
        assert_eq!(frame_action(Duration::from_millis(101)), FrameAction::Skip);
        assert_eq!(frame_action(Duration::from_secs(5)), FrameAction::Skip);
        // Longer than the timeline tolerates: do not hand out the missed slots at all.
        assert_eq!(
            frame_action(Duration::from_millis(5001)),
            FrameAction::Restart
        );
        assert_eq!(frame_action(Duration::from_secs(600)), FrameAction::Restart);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut b = Backoff::new();
        let delays: Vec<u64> = (0..8)
            .map(|_| u64::try_from(b.fail().as_millis()).unwrap())
            .collect();
        assert_eq!(delays, [250, 500, 1000, 2000, 4000, 8000, 10_000, 10_000]);
        assert_eq!(b.failures(), 8);
        for _ in 0..100 {
            assert_eq!(b.fail(), Duration::from_secs(10));
        }
        b.succeed();
        assert_eq!(b.fail(), Duration::from_millis(250));
    }

    #[test]
    fn log_rate_limit() {
        assert!(should_log(1, 600));
        assert!(!should_log(2, 600));
        assert!(should_log(600, 600));
        assert!(!should_log(601, 600));
    }

    #[test]
    fn stalls_are_measured_from_the_last_advance() {
        let s = Duration::from_secs;
        let mut w = ProgressWatch::new(0, s(10));
        assert_eq!(w.observe(0, s(11)), s(1));
        assert_eq!(w.observe(5, s(12)), s(0));
        assert_eq!(w.observe(5, s(15)), s(3));
        assert!(w.observe(5, s(15)) > AUDIO_STALL);
        assert_eq!(w.observe(6, s(16)), s(0));
        // After the watcher itself was away, the count starts again.
        assert_eq!(w.observe(6, s(60)), s(44));
        w.rearm(s(60));
        assert_eq!(w.observe(6, s(61)), s(1));
    }

    #[test]
    fn disk_thresholds() {
        assert!(can_start_recording(None));
        assert!(can_start_recording(Some(MIN_FREE_TO_START)));
        assert!(!can_start_recording(Some(MIN_FREE_TO_START - 1)));
        assert!(!must_stop_recording(None));
        assert!(!must_stop_recording(Some(MIN_FREE_WHILE_RECORDING)));
        assert!(must_stop_recording(Some(MIN_FREE_WHILE_RECORDING - 1)));
        assert!(clip_fits(None, u64::MAX));
        assert!(clip_fits(Some(200 * MIB), 100 * MIB));
        assert!(!clip_fits(Some(150 * MIB), 100 * MIB));
    }

    #[test]
    fn replay_sizing() {
        assert_eq!(
            replay_retention(Duration::from_secs(60)),
            Duration::from_secs(62)
        );
        assert_eq!(replay_byte_cap(MIB), 256 * MIB);
        assert_eq!(replay_byte_cap(4096 * MIB), 4096 * MIB);
    }

    #[test]
    fn audio_status_maps_to_what_the_user_sees() {
        let status = |active, fallback| AudioStatus {
            requested: CapturedSource::Game { pid: 7 },
            active,
            fallback,
            generation: 1,
        };
        assert_eq!(audio_capture(None), AudioCapture::Unavailable);
        assert_eq!(
            audio_capture(Some(status(CapturedSource::Game { pid: 7 }, None))),
            AudioCapture::Game
        );
        // Starting up or fading: still system audio, and no fallback to report.
        assert_eq!(
            audio_capture(Some(status(CapturedSource::System, None))),
            AudioCapture::System
        );
        assert_eq!(
            audio_capture(Some(status(
                CapturedSource::System,
                Some(Fallback::GameExited { pid: 7 })
            ))),
            AudioCapture::SystemFallback(AudioFallback::ProcessExited)
        );
        for fallback in [
            Fallback::GameCaptureFailed { pid: 7 },
            Fallback::GameCaptureLost { pid: 7 },
        ] {
            assert_eq!(
                audio_capture(Some(status(CapturedSource::System, Some(fallback)))),
                AudioCapture::SystemFallback(AudioFallback::CaptureFailed)
            );
        }
    }
}
