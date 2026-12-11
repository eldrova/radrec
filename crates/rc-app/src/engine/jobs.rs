//! Work that touches the disk, done on short-lived worker threads: saving a clip and finishing
//! a recording. Nothing here runs on a real-time thread.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_capture::qpc_ticks;
use rc_mux::{ClipAudio, ClipSummary, RecordingSummary};

use super::policy::{self, Cut};
use super::router::{Router, SnapshotError};
use super::sys;
use super::timeline::{Timeline, ticks_to_duration};

/// Longest wait, counted from the key press, for both tracks to reach the press time before a
/// clip is cut anyway. Audio normally arrives about 170 ms behind real time (150 ms of mixer
/// latency plus one AAC frame), video 30 to 80 ms (the encoder's B-frame delay).
pub const CLIP_WAIT: Duration = Duration::from_millis(1000);
/// Longest wait for a stopped recording's last packets before it is finished without them.
pub const RECORDING_TAIL_WAIT: Duration = Duration::from_millis(1500);
/// Added to the snapshot length so the clip certainly reaches back to "press minus N".
const SNAPSHOT_SLACK: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(5);

/// Runs `work` on a named thread and hands its result to `done` (`None` if it panicked), so a
/// job can never end without the controller hearing about it.
pub fn spawn<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(Option<T>) + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_owned()).spawn(move || {
        // The panic hook has already logged a panic by the time `done` sees `None`.
        done(catch_unwind(AssertUnwindSafe(work)).ok());
    })
}

fn wait_until(deadline: Instant, ready: impl Fn() -> bool) -> bool {
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL);
    }
}

// ---------------------------------------------------------------------------------------------
// Clips
// ---------------------------------------------------------------------------------------------

/// Everything a clip job needs; all of it is captured when the key is pressed.
#[derive(Debug)]
pub struct ClipJob {
    /// QPC time of the key press: the clip ends here.
    pub press_qpc: i64,
    /// The user's "last N seconds".
    pub replay_length: Duration,
    /// Where to write; the name is already reserved for this job.
    pub path: PathBuf,
    pub timeline: Timeline,
    pub router: Arc<Router>,
}

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error("nothing is buffered yet")]
    NothingBuffered,
    #[error("not enough free disk space for a clip of {bytes} bytes")]
    DiskFull { bytes: u64 },
    #[error(transparent)]
    Mux(#[from] rc_mux::Error),
}

impl ClipError {
    /// What the user is told.
    pub fn user_message(&self) -> String {
        match self {
            Self::NothingBuffered => "Klip kaydedilemedi: henüz kaydedilmiş görüntü yok.".into(),
            Self::DiskFull { .. } => "Klip kaydedilemedi: diskte yeterli boş yer yok.".into(),
            Self::Mux(rc_mux::Error::Io(error)) => {
                format!("Klip kaydedilemedi: dosya yazılamadı ({error}).")
            }
            Self::Mux(_) => "Klip kaydedilemedi (ayrıntı günlük dosyasında).".into(),
        }
    }
}

impl From<SnapshotError> for ClipError {
    fn from(_: SnapshotError) -> Self {
        Self::NothingBuffered
    }
}

/// Saves the last N seconds before the key press.
///
/// The audio stage runs behind real time, so a snapshot taken at once would end in silence.
/// The job waits (bounded) until both tracks have reached the press time, snapshots, drops the
/// video that came after the press and muxes; the muxer ends the audio with the video.
pub fn save_clip(job: &ClipJob) -> Result<ClipSummary, ClipError> {
    let cut = Cut::at(job.timeline.stamp(job.press_qpc));
    let now = Instant::now();
    let press = now
        .checked_sub(ticks_to_duration(qpc_ticks() - job.press_qpc))
        .unwrap_or(now);
    let complete = wait_until(press + CLIP_WAIT, || job.router.reached(cut));
    let waited = press.elapsed();
    if !complete {
        tracing::warn!(
            ?waited,
            video = ?job.router.newest_video_pts(),
            audio = ?job.router.newest_audio_end(),
            ?cut,
            "clip: the tracks did not reach the press time; saving what there is"
        );
    }

    let snapshot = job
        .router
        .snapshot(job.replay_length + waited + SNAPSHOT_SLACK)?;
    let video = policy::trim_video(snapshot.clip.video, cut);
    if video.is_empty() {
        return Err(ClipError::NothingBuffered);
    }
    let audio_packets = policy::longest_contiguous(&snapshot.clip.audio);
    if audio_packets.len() != snapshot.clip.audio.len() {
        tracing::warn!(
            kept = audio_packets.len(),
            of = snapshot.clip.audio.len(),
            "clip: the audio has a hole (the audio stage was restarted); keeping the longest run"
        );
    }
    let audio = match (&snapshot.audio, audio_packets.is_empty()) {
        (Some(config), false) => Some(ClipAudio {
            config,
            packets: audio_packets,
        }),
        _ => None,
    };

    let bytes: u64 = video
        .iter()
        .chain(audio_packets)
        .map(|p| u64::try_from(p.data.len()).unwrap_or(u64::MAX))
        .sum();
    if let Some(dir) = job.path.parent()
        && !policy::clip_fits(sys::free_space(dir), bytes)
    {
        return Err(ClipError::DiskFull { bytes });
    }

    let summary = rc_mux::write_clip_file(&job.path, &snapshot.video, &video, audio)?;
    tracing::info!(
        duration = ?summary.duration,
        video_frames = summary.video_frames,
        audio_frames = summary.audio_frames,
        bytes = summary.bytes,
        ?waited,
        // The measurement tools map file time back to the clock with these.
        first_video_pts = video.first().map(|p| p.pts),
        last_video_pts = cut.last_video_pts,
        path = %job.path.display(),
        "clip saved"
    );
    Ok(summary)
}

// ---------------------------------------------------------------------------------------------
// Recordings
// ---------------------------------------------------------------------------------------------

/// Takes a stopped recording out of the router once its last packets have arrived (or the
/// wait is over) and finishes the file.
///
/// A recording that never received its first frame leaves no file behind; that is reported as
/// [`rc_mux::Error::NoVideo`].
pub fn finish_recording(
    router: &Router,
    id: u64,
    path: &Path,
    wait: Duration,
) -> Result<RecordingSummary, rc_mux::Error> {
    if !wait_until(Instant::now() + wait, || router.recording_drained(id)) {
        tracing::warn!(
            id,
            "recording: the last packets did not arrive in time; finishing without them"
        );
    }
    let writer = router.take_recording(id).ok_or(rc_mux::Error::Stopped)?;
    let result = writer.finish();
    if matches!(result, Err(rc_mux::Error::NoVideo))
        && let Err(error) = std::fs::remove_file(path)
    {
        tracing::warn!(path = %path.display(), %error, "empty recording file could not be removed");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_reports_its_result_or_its_panic() {
        let (tx, rx) = std::sync::mpsc::channel();
        let ok = tx.clone();
        spawn("job-ok", || 7, move |r| ok.send(r).unwrap())
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(rx.recv().unwrap(), Some(7));
        #[expect(clippy::panic, reason = "the test is about a panicking job")]
        let work = || -> i32 { panic!("job panic (expected in this test)") };
        spawn("job-panic", work, move |r| tx.send(r).unwrap())
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(rx.recv().unwrap(), None);
    }

    #[test]
    fn waiting_stops_at_the_deadline_or_when_ready() {
        let start = Instant::now();
        assert!(wait_until(start + Duration::from_secs(5), || true));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!wait_until(
            Instant::now() + Duration::from_millis(20),
            || false
        ));
        assert!(start.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn clip_errors_have_turkish_messages() {
        assert!(
            ClipError::NothingBuffered
                .user_message()
                .starts_with("Klip kaydedilemedi")
        );
        assert!(
            ClipError::DiskFull { bytes: 1 }
                .user_message()
                .contains("boş yer yok")
        );
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "erişim engellendi");
        assert!(
            ClipError::Mux(rc_mux::Error::Io(io))
                .user_message()
                .contains("erişim engellendi")
        );
    }
}
