//! The engine's decisions as pure functions: file names, where a clip is cut, which packets a
//! recording takes, when to retry and when to give up. Nothing here touches the clock, the disk
//! or a device, so all of it is unit-tested.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_audio::{AudioSource as CapturedSource, AudioStatus, Fallback};
use rc_core::{Packet, SyncPoint};

use super::timeline::{FRAME_PTS, Timeline, video_to_audio};
use super::{AudioCapture, AudioFallback};

// ---------------------------------------------------------------------------------------------
// File names
// ---------------------------------------------------------------------------------------------

/// Name used in file names when no game is running.
pub const DESKTOP_NAME: &str = "Masaüstü";
/// Name used when a game's title has no character a file name may contain.
const UNNAMED_GAME: &str = "Oyun";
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

/// `<game name or "Masaüstü"> <yyyy-MM-dd HH-mm-ss>`, without extension.
pub fn file_stem(game: Option<&str>, time: LocalTime) -> String {
    let name = game.map_or_else(|| DESKTOP_NAME.to_owned(), sanitize_name);
    format!(
        "{name} {:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        time.year, time.month, time.day, time.hour, time.minute, time.second
    )
}

/// `dir\<stem>.mp4`, or `dir\<stem> (2).mp4` and so on: the first name for which `taken` is
/// false. `taken` must cover both files on disk and names promised to jobs still running.
pub fn unique_path(dir: &Path, stem: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let first = dir.join(format!("{stem}.mp4"));
    if !taken(&first) {
        return first;
    }
    (2u32..)
        .map(|n| dir.join(format!("{stem} ({n}).mp4")))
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
}

/// Keeps the video up to and including the cut frame. The result is empty when nothing is left
/// or when what is left does not start on a key frame (it could not be decoded).
pub fn trim_video(mut video: Vec<Packet>, cut: Cut) -> Vec<Packet> {
    let keep = video.partition_point(|p| p.pts <= cut.last_video_pts);
    video.truncate(keep);
    if video.first().is_some_and(|p| p.sync == SyncPoint::Yes) {
        video
    } else {
        Vec::new()
    }
}

/// The longest run of audio packets without a gap.
///
/// The audio stage produces a gapless stream, so normally this is everything. After the audio
/// pipeline has been restarted the buffer holds two runs with a hole between them; an MP4 audio
/// track cannot represent the hole, and a file with both runs would play everything after the
/// hole early. One run with silence around it keeps picture and sound together.
pub fn longest_contiguous(audio: &[Packet]) -> &[Packet] {
    let mut best = 0..0;
    let mut start = 0;
    for i in 1..=audio.len() {
        let breaks = match (audio.get(i - 1), audio.get(i)) {
            (Some(previous), Some(next)) => next.pts != previous.end_pts(),
            _ => true,
        };
        if breaks {
            if i - start > best.len() {
                best = start..i;
            }
            start = i;
        }
    }
    audio.get(best).unwrap_or(&[])
}

// ---------------------------------------------------------------------------------------------
// Which packets a recording takes
// ---------------------------------------------------------------------------------------------

/// What to do with a packet offered to a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Push,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// A key frame has been asked for but the encoder has not taken the request yet.
    AwaitingRequest,
    /// The key frame was requested on the frame with this `pts`; the file starts there.
    AwaitingKey {
        from_pts: i64,
    },
    Open,
    /// The stream this recording belongs to has ended (encoder rebuilt with a different
    /// format, or audio restarted); nothing more is accepted.
    Closed,
}

/// Decides, packet by packet, what goes into one recording file.
///
/// A recording starts exactly on the key frame that was forced for it and ends on the cut the
/// stop request defines; audio runs from before the first frame (the writer keeps what it needs
/// as pre-roll) to the end of the last frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingFilter {
    gate: Gate,
    cut: Option<Cut>,
    video_done: bool,
    audio_done: bool,
    first_video_pts: Option<i64>,
}

impl Default for RecordingFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingFilter {
    pub const fn new() -> Self {
        Self {
            gate: Gate::AwaitingRequest,
            cut: None,
            video_done: false,
            audio_done: false,
            first_video_pts: None,
        }
    }

    /// The encoder accepted a forced key frame for the frame with this `pts`.
    pub fn key_requested(&mut self, pts: i64) {
        if self.gate == Gate::AwaitingRequest {
            self.gate = Gate::AwaitingKey { from_pts: pts };
        }
    }

    /// The user asked to stop: nothing after `cut` is taken.
    pub fn stop(&mut self, cut: Cut) {
        if self.cut.is_none() {
            self.cut = Some(cut);
        }
    }

    /// The stream ended under the recording; see [`Gate::Closed`].
    pub fn close(&mut self) {
        self.gate = Gate::Closed;
    }

    pub fn is_closed(&self) -> bool {
        self.gate == Gate::Closed
    }

    /// `pts` of the key frame the file starts with, once it has arrived.
    pub fn first_video_pts(&self) -> Option<i64> {
        self.first_video_pts
    }

    pub fn video(&mut self, pts: i64, sync: SyncPoint) -> Verdict {
        if self.gate == Gate::Closed {
            return Verdict::Skip;
        }
        if let Some(cut) = self.cut
            && pts > cut.last_video_pts
        {
            self.video_done = true;
            return Verdict::Skip;
        }
        match self.gate {
            Gate::Open => {}
            Gate::AwaitingKey { from_pts } if sync == SyncPoint::Yes && pts >= from_pts => {
                self.gate = Gate::Open;
                self.first_video_pts = Some(pts);
            }
            Gate::AwaitingRequest | Gate::AwaitingKey { .. } | Gate::Closed => {
                return Verdict::Skip;
            }
        }
        if self.cut.is_some_and(|cut| pts == cut.last_video_pts) {
            self.video_done = true;
        }
        Verdict::Push
    }

    pub fn audio(&mut self, pts: i64, end_pts: i64) -> Verdict {
        if self.gate == Gate::Closed {
            return Verdict::Skip;
        }
        if let Some(cut) = self.cut {
            if pts >= cut.audio_end {
                self.audio_done = true;
                return Verdict::Skip;
            }
            if end_pts >= cut.audio_end {
                self.audio_done = true;
            }
        }
        Verdict::Push
    }

    /// Whether a stopped recording has everything it is going to get. `audio_running` says
    /// whether the audio stage is producing packets at all.
    pub fn drained(&self, audio: AudioFlow) -> bool {
        if self.gate == Gate::Closed {
            return true;
        }
        self.cut.is_some() && self.video_done && (self.audio_done || audio == AudioFlow::Stopped)
    }
}

/// Whether the audio stage is delivering packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFlow {
    Running,
    Stopped,
}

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
}

pub fn frame_action(lateness: Duration) -> FrameAction {
    if lateness > MAX_FRAME_LATENESS {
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
}

/// Audio that produces no packet for this long is considered dead and restarted. The stage
/// emits about 47 packets a second, silence included.
pub const AUDIO_STALL: Duration = Duration::from_secs(2);
/// A video thread that serves no frame slot for this long is reported to the user.
pub const VIDEO_STALL: Duration = Duration::from_secs(5);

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

/// The replay buffer's byte cap: room for 150 Mbit/s, several times what constant-QP 1440p60
/// produces, so it only ever acts as a safety net. Never below 256 MiB.
pub fn replay_byte_cap(replay_length: Duration) -> u64 {
    const BYTES_PER_SECOND: u64 = 150_000_000 / 8;
    let seconds = replay_retention(replay_length).as_secs().saturating_add(1);
    seconds.saturating_mul(BYTES_PER_SECOND).max(256 * MIB)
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
    use std::sync::Arc;

    use rc_core::Track;

    use super::*;

    fn time() -> LocalTime {
        LocalTime {
            year: 2026,
            month: 3,
            day: 7,
            hour: 9,
            minute: 5,
            second: 1,
        }
    }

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
        assert_eq!(sanitize_name("..."), "Oyun");
        assert_eq!(sanitize_name(""), "Oyun");
        assert_eq!(sanitize_name("Çılgın Şöför™"), "Çılgın Şöför™");
        let long = "x".repeat(200);
        assert_eq!(sanitize_name(&long).chars().count(), 60);
        // Truncation must not leave a trailing space or dot behind.
        let awkward = format!("{} .tail", "y".repeat(59));
        assert_eq!(sanitize_name(&awkward), "y".repeat(59));
    }

    #[test]
    fn stems_follow_the_pattern() {
        assert_eq!(file_stem(None, time()), "Masaüstü 2026-03-07 09-05-01");
        assert_eq!(
            file_stem(Some("Elden Ring"), time()),
            "Elden Ring 2026-03-07 09-05-01"
        );
        assert_eq!(file_stem(Some("???"), time()), "Oyun 2026-03-07 09-05-01");
    }

    #[test]
    fn existing_names_are_never_reused() {
        let dir = Path::new(r"D:\Clips");
        let none = unique_path(dir, "A 1", |_| false);
        assert_eq!(none, dir.join("A 1.mp4"));
        let taken = [dir.join("A 1.mp4"), dir.join("A 1 (2).mp4")];
        let third = unique_path(dir, "A 1", |p| taken.iter().any(|t| t == p));
        assert_eq!(third, dir.join("A 1 (3).mp4"));
    }

    fn video(frame: i64, sync: SyncPoint) -> Packet {
        Packet {
            track: Track::Video,
            pts: frame * FRAME_PTS,
            dts: frame * FRAME_PTS,
            duration: 1000,
            sync,
            data: Arc::from(&[0u8; 2][..]),
        }
    }

    fn audio(pts: i64) -> Packet {
        Packet {
            track: Track::Audio,
            pts,
            dts: pts,
            duration: 1024,
            sync: SyncPoint::Yes,
            data: Arc::from(&[0u8; 2][..]),
        }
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
    }

    #[test]
    fn video_after_the_cut_is_dropped() {
        let packets: Vec<Packet> = (0..6)
            .map(|n| {
                video(
                    n,
                    if n == 0 {
                        SyncPoint::Yes
                    } else {
                        SyncPoint::No
                    },
                )
            })
            .collect();
        let cut = Cut {
            last_video_pts: 3_000,
            audio_end: 0,
        };
        let kept = trim_video(packets.clone(), cut);
        assert_eq!(kept.len(), 4);
        assert_eq!(kept.last().map(|p| p.pts), Some(3_000));
        // A frame index missing at the cut (an overloaded frame) keeps the one before it.
        let mut gappy = packets.clone();
        gappy.remove(3);
        assert_eq!(trim_video(gappy, cut).last().map(|p| p.pts), Some(2_000));
        // Everything is after the cut, or the remainder does not start on a key frame.
        let before = Cut {
            last_video_pts: -1_000,
            audio_end: 0,
        };
        assert!(trim_video(packets.clone(), before).is_empty());
        let headless: Vec<Packet> = packets.into_iter().skip(1).collect();
        assert!(trim_video(headless, cut).is_empty());
    }

    #[test]
    fn audio_keeps_its_longest_gapless_run() {
        let pts = |packets: &[Packet]| packets.iter().map(|p| p.pts).collect::<Vec<_>>();
        let gapless: Vec<Packet> = (0..5).map(|n| audio(n * 1024)).collect();
        assert_eq!(longest_contiguous(&gapless).len(), 5);
        assert!(longest_contiguous(&[]).is_empty());
        assert_eq!(longest_contiguous(&gapless[..1]).len(), 1);

        // Two packets, a hole, three packets: the three win.
        let holed = [
            audio(0),
            audio(1024),
            audio(9216),
            audio(10_240),
            audio(11_264),
        ];
        assert_eq!(pts(longest_contiguous(&holed)), [9216, 10_240, 11_264]);
        // Three then two: the three win, and a tie keeps the earlier run.
        let front = [
            audio(0),
            audio(1024),
            audio(2048),
            audio(9216),
            audio(10_240),
        ];
        assert_eq!(pts(longest_contiguous(&front)), [0, 1024, 2048]);
        let tie = [audio(0), audio(1024), audio(9216), audio(10_240)];
        assert_eq!(pts(longest_contiguous(&tie)), [0, 1024]);
    }

    #[test]
    fn a_recording_starts_on_its_forced_key_frame() {
        let mut f = RecordingFilter::new();
        // Audio is taken from the start (the writer keeps the pre-roll it needs).
        assert_eq!(f.audio(0, 1024), Verdict::Push);
        // Frames already inside the encoder, even a scheduled key frame, are not the start.
        assert_eq!(f.video(10_000, SyncPoint::Yes), Verdict::Skip);
        f.key_requested(13_000);
        assert_eq!(f.video(11_000, SyncPoint::No), Verdict::Skip);
        assert_eq!(f.video(12_000, SyncPoint::Yes), Verdict::Skip);
        assert_eq!(f.first_video_pts(), None);
        assert_eq!(f.video(13_000, SyncPoint::Yes), Verdict::Push);
        assert_eq!(f.first_video_pts(), Some(13_000));
        assert_eq!(f.video(14_000, SyncPoint::No), Verdict::Push);
        // A second request does not move the start.
        f.key_requested(20_000);
        assert_eq!(f.video(15_000, SyncPoint::No), Verdict::Push);
    }

    #[test]
    fn a_dropped_forced_frame_starts_on_the_next_key_frame() {
        let mut f = RecordingFilter::new();
        f.key_requested(13_000);
        // Frame 13 never comes out; a later key frame is accepted, a non-key frame is not.
        assert_eq!(f.video(14_000, SyncPoint::No), Verdict::Skip);
        assert_eq!(f.video(15_000, SyncPoint::Yes), Verdict::Push);
    }

    #[test]
    fn a_recording_ends_on_its_cut() {
        let mut f = RecordingFilter::new();
        f.key_requested(0);
        assert_eq!(f.video(0, SyncPoint::Yes), Verdict::Push);
        assert!(!f.drained(AudioFlow::Running));
        let cut = Cut {
            last_video_pts: 2_000,
            audio_end: 2_400,
        };
        f.stop(cut);
        // A later stop request does not move the end.
        f.stop(Cut {
            last_video_pts: 9_000,
            audio_end: 9_999,
        });
        assert_eq!(f.video(1_000, SyncPoint::No), Verdict::Push);
        assert!(!f.drained(AudioFlow::Running));
        assert_eq!(f.video(2_000, SyncPoint::No), Verdict::Push);
        assert_eq!(f.video(3_000, SyncPoint::No), Verdict::Skip);
        // Video is complete; audio trails and is still wanted.
        assert!(!f.drained(AudioFlow::Running));
        assert!(f.drained(AudioFlow::Stopped));
        assert_eq!(f.audio(1024, 2048), Verdict::Push);
        assert!(!f.drained(AudioFlow::Running));
        assert_eq!(f.audio(2048, 3072), Verdict::Push, "covers the last frame");
        assert!(f.drained(AudioFlow::Running));
        assert_eq!(f.audio(3072, 4096), Verdict::Skip);
    }

    #[test]
    fn a_missing_last_frame_still_ends_the_video() {
        let mut f = RecordingFilter::new();
        f.key_requested(0);
        assert_eq!(f.video(0, SyncPoint::Yes), Verdict::Push);
        f.stop(Cut {
            last_video_pts: 2_000,
            audio_end: 2_400,
        });
        assert_eq!(f.video(3_000, SyncPoint::No), Verdict::Skip);
        assert_eq!(f.audio(2048, 3072), Verdict::Push);
        assert!(f.drained(AudioFlow::Running));
    }

    #[test]
    fn a_closed_recording_takes_nothing() {
        let mut f = RecordingFilter::new();
        f.key_requested(0);
        assert_eq!(f.video(0, SyncPoint::Yes), Verdict::Push);
        f.close();
        assert!(f.is_closed());
        assert_eq!(f.video(1_000, SyncPoint::Yes), Verdict::Skip);
        assert_eq!(f.audio(0, 1024), Verdict::Skip);
        assert!(f.drained(AudioFlow::Running));
    }

    #[test]
    fn late_frames_are_skipped_not_encoded() {
        assert_eq!(frame_action(Duration::ZERO), FrameAction::Encode);
        assert_eq!(frame_action(Duration::from_millis(40)), FrameAction::Encode);
        assert_eq!(frame_action(Duration::from_millis(101)), FrameAction::Skip);
        assert_eq!(frame_action(Duration::from_secs(600)), FrameAction::Skip);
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
        assert_eq!(replay_byte_cap(Duration::from_secs(5)), 256 * MIB);
        assert_eq!(replay_byte_cap(Duration::from_secs(600)), 603 * 18_750_000);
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
