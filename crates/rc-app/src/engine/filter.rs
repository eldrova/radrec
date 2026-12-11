//! Which packets a recording takes: a pure, unit-tested decision per packet.

use rc_core::SyncPoint;

use super::policy::Cut;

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
    /// The stream this recording belongs to has ended under it (a different encoder output,
    /// a hole in the timeline, a writer that cannot go on); nothing more is accepted.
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

    /// The stream ended under the recording after the frame `cut` names, which the recording
    /// already has: no more video is due, only the audio up to the end of that frame. An
    /// earlier stop request keeps its cut.
    pub fn end_at_last_frame(&mut self, cut: Cut) {
        self.stop(cut);
        self.video_done = true;
    }

    /// The recording can take nothing more; see [`Gate::Closed`].
    pub fn close(&mut self) {
        self.gate = Gate::Closed;
    }

    #[cfg(test)]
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

    /// Whether a stopped recording has everything it is going to get. `audio` says whether the
    /// audio stage is producing packets at all.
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_stream_that_ends_leaves_only_the_audio_of_the_last_frame_due() {
        let mut f = RecordingFilter::new();
        f.key_requested(0);
        assert_eq!(f.video(0, SyncPoint::Yes), Verdict::Push);
        assert_eq!(f.video(1_000, SyncPoint::No), Verdict::Push);
        // The encoder is replaced after frame 1, which ends at sample 1600.
        f.end_at_last_frame(Cut {
            last_video_pts: 1_000,
            audio_end: 1_600,
        });
        assert!(!f.drained(AudioFlow::Running));
        assert!(f.drained(AudioFlow::Stopped));
        assert_eq!(f.video(2_000, SyncPoint::Yes), Verdict::Skip);
        assert_eq!(f.audio(0, 1024), Verdict::Push);
        assert_eq!(f.audio(1024, 2048), Verdict::Push);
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
}
