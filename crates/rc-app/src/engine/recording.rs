//! One recording, looked after by its own thread (`rc-recording`) from the key press that
//! starts it to the finished file.
//!
//! The thread does everything about a recording that may take time: creating the folder and
//! the file, checking the free space, waiting for the last packets after a stop, and finishing
//! the file. The controller only starts it and tells it when to stop; the packet path talks to
//! it through the [`RecordingLink`]'s atomics. So neither the controller nor a real-time thread
//! ever waits for the disk, and a recording is finished and reported even when the controller
//! that started it is gone.
//!
//! What the user is told when a recording ends is decided in one place, [`user_message`], from
//! why it stopped and how finishing the file went.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use rc_capture::qpc_ticks;
use rc_mux::{FinishOptions, RecordingEnd, RecordingOptions, RecordingSummary, RecordingWriter};

#[cfg(feature = "diagnostics")]
use super::diag::Faults;
use super::filter::AudioFlow;
use super::policy::{self, Cut};
use super::real::{Msg, Names, tell};
use super::router::{Ended, RecordingLink, Router};
use super::sys;
use super::timeline::Timeline;

/// How often the thread looks at its recording.
const POLL: Duration = Duration::from_millis(100);
/// How often free disk space is checked while recording.
const DISK_CHECK: Duration = Duration::from_secs(5);
/// Longest wait for a stopped recording's last packets before it is finished without them.
const TAIL_WAIT: Duration = Duration::from_millis(1500);
/// Longest wait for the writer to put what is queued on disk and finish the file.
const FINISH_TIMEOUT: Duration = Duration::from_secs(15);
/// How often a recording that has no picture yet, or lost its place in the stream, asks for a
/// key frame again.
const KEY_FRAME_RETRY: Duration = Duration::from_secs(1);
/// A recording that ran longer than this without a single frame is not just "too short".
const NO_VIDEO_IS_A_FAILURE_AFTER: Duration = Duration::from_secs(2);

/// Why a recording stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// The user stopped it.
    User,
    /// The application is quitting.
    Shutdown,
    /// The controller that started it is gone (it panicked and is being replaced).
    EngineRestarted,
    /// The file has no audio track and audio became available: the recording goes on in a
    /// file that has one.
    AudioArrived,
    /// Free disk space fell below [`policy::MIN_FREE_WHILE_RECORDING`].
    DiskLow,
    /// The packet path ended it; see [`Ended`].
    Ended(Ended),
}

/// The controller's request to stop.
#[derive(Debug, Clone, Copy)]
pub struct Stop {
    /// The instant the recording ends at (QPC ticks).
    pub at_qpc: i64,
    pub cause: StopCause,
}

/// Whether the file has an audio track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audio {
    Present,
    Absent,
}

/// Whether the recording goes on in another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continued {
    InNewFile,
    No,
}

/// Everything a recording's thread needs.
pub struct Job {
    pub id: u64,
    pub dir: PathBuf,
    /// File name without extension.
    pub stem: String,
    pub timeline: Timeline,
    pub router: Arc<Router>,
    pub options: RecordingOptions,
    pub names: Names,
    pub results: SyncSender<Msg>,
    /// Dropping the sender is a stop request too: the controller is gone.
    pub stop: Receiver<Stop>,
    #[cfg(feature = "diagnostics")]
    pub faults: Arc<Faults>,
}

/// Why a recording did not begin.
#[derive(Debug)]
pub enum StartError {
    NoVideoStream,
    Folder(std::io::Error),
    DiskFull,
    File(rc_mux::Error),
    /// The streams kept changing while the file was being created.
    StreamsChanging,
}

#[derive(Debug)]
pub enum Outcome {
    NotStarted(StartError),
    Finished(Result<RecordingSummary, rc_mux::Error>),
    Panicked,
}

/// A recording thread's last report.
#[derive(Debug)]
pub struct Done {
    pub id: u64,
    pub dir: PathBuf,
    pub cause: StopCause,
    pub outcome: Outcome,
    /// From the file's creation to the stop.
    pub ran_for: Duration,
}

/// Starts the thread that makes and minds one recording. Its last act is a
/// [`Msg::RecordingDone`], whatever happens.
pub fn spawn(job: Job) -> std::io::Result<()> {
    thread::Builder::new()
        .name("rc-recording".into())
        .spawn(move || {
            let mut run = Run {
                cause: StopCause::User,
                ran_for: Duration::ZERO,
            };
            // The panic hook has logged a panic by the time this sees it.
            let outcome =
                catch_unwind(AssertUnwindSafe(|| run.record(&job))).unwrap_or_else(|_| {
                    // Dropping the writer makes its own thread finish the file.
                    drop(job.router.take_recording(job.id));
                    Outcome::Panicked
                });
            tell(
                &job.results,
                Msg::RecordingDone(Done {
                    id: job.id,
                    dir: job.dir.clone(),
                    cause: run.cause,
                    outcome,
                    ran_for: run.ran_for,
                }),
            );
        })
        .map(|_thread| ())
}

struct Run {
    cause: StopCause,
    ran_for: Duration,
}

fn free_space(job: &Job) -> Option<u64> {
    #[cfg(feature = "diagnostics")]
    if let Some(pretended) = job.faults.free_space() {
        return Some(pretended);
    }
    sys::free_space(&job.dir)
}

/// Creates the file for the streams being produced right now and hands its writer to the
/// router.
fn begin(job: &Job, path: &Path, link: &Arc<RecordingLink>) -> Result<Audio, StartError> {
    // The streams can change between reading them and adding the recording (an encoder
    // rebuild); the router refuses a writer made for other streams, and this tries again.
    for _ in 0..3 {
        let tracks = job.router.tracks();
        let video = tracks.video.ok_or(StartError::NoVideoStream)?;
        // Without a running audio stage the file is video only; when audio comes back the
        // controller moves the recording to a new file that has it.
        let audio = tracks
            .audio
            .filter(|_| job.router.audio_flow() == AudioFlow::Running);
        let writer =
            RecordingWriter::create(path, video.clone(), audio.clone(), job.options.clone())
                .map_err(StartError::File)?;
        match job
            .router
            .add_recording(job.id, writer, link, &video, audio.as_ref())
        {
            Ok(()) => {
                return Ok(if audio.is_some() {
                    Audio::Present
                } else {
                    Audio::Absent
                });
            }
            Err(stale) => {
                // Nothing was written: finishing removes the empty file, so the name is free
                // for the next attempt.
                if let Err(error) = stale.0.finish() {
                    tracing::debug!(%error, "recording: writer for outdated streams discarded");
                }
            }
        }
    }
    Err(StartError::StreamsChanging)
}

impl Run {
    fn record(&mut self, job: &Job) -> Outcome {
        if let Err(error) = std::fs::create_dir_all(&job.dir) {
            return Outcome::NotStarted(StartError::Folder(error));
        }
        let free = free_space(job);
        if !policy::can_start_recording(free) {
            tracing::error!(?free, "not enough free space to start a recording");
            return Outcome::NotStarted(StartError::DiskFull);
        }
        let path = job.names.reserve(&job.dir, &job.stem);
        let link = RecordingLink::new();
        let begun = begin(job, &path, &link);
        let audio = match begun {
            Ok(audio) => audio,
            Err(error) => {
                job.names.release(&path);
                return Outcome::NotStarted(error);
            }
        };
        tracing::info!(id = job.id, ?audio, path = %path.display(), "recording started");
        tell(&job.results, Msg::RecordingReady { id: job.id, audio });

        let started = Instant::now();
        let end = self.mind(job, &link);
        self.ran_for = started.elapsed();
        if !link.ended().is_some_and(Ended::writer_is_done) {
            let deadline = Instant::now() + TAIL_WAIT;
            while !link.drained() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if !link.drained() {
                tracing::warn!(
                    id = job.id,
                    "recording: the last packets did not arrive in time; finishing without them"
                );
            }
        }
        let result = match job.router.take_recording(job.id) {
            Some(writer) => writer.finish_with(FinishOptions {
                end,
                timeout: Some(FINISH_TIMEOUT),
            }),
            None => Err(rc_mux::Error::Stopped),
        };
        job.names.release(&path);
        Outcome::Finished(result)
    }

    /// Watches the running recording until something stops it. Returns where the file is to
    /// end (video timescale), when that is known.
    fn mind(&mut self, job: &Job, link: &RecordingLink) -> Option<i64> {
        let mut first_frame_seen = false;
        let mut last_disk_check = Instant::now();
        let mut last_key_request = Instant::now();
        loop {
            let stop = match job.stop.recv_timeout(POLL) {
                Ok(stop) => Some(stop),
                Err(RecvTimeoutError::Disconnected) => Some(Stop {
                    at_qpc: qpc_ticks(),
                    cause: StopCause::EngineRestarted,
                }),
                Err(RecvTimeoutError::Timeout) => None,
            };
            // What the packet path decided comes first: it is the earlier event, and the
            // recording already ends where it says.
            if let Some(why) = link.ended() {
                tracing::error!(id = job.id, ?why, "recording cannot continue");
                self.cause = StopCause::Ended(why);
                if stop.is_none() {
                    tell(
                        &job.results,
                        Msg::RecordingEnded {
                            id: job.id,
                            cause: self.cause,
                        },
                    );
                }
                return link.end_pts();
            }
            if let Some(stop) = stop {
                self.cause = stop.cause;
                return Some(self.stop_at(job, stop.at_qpc));
            }

            if !first_frame_seen && let Some(first_video_pts) = link.first_video_pts() {
                first_frame_seen = true;
                // The measurement tools map file time back to the clock with this.
                tracing::info!(
                    id = job.id,
                    first_video_pts,
                    "recording: first frame written"
                );
            }
            if last_key_request.elapsed() >= KEY_FRAME_RETRY {
                last_key_request = Instant::now();
                // Before the first frame the recording waits for the key frame that was asked
                // for when it was added; asking again costs one more key frame at worst.
                // Afterwards the writer says when it dropped a packet and needs one.
                let lost_its_place = job
                    .router
                    .recording_stats(job.id)
                    .is_some_and(|stats| stats.waiting_for_key_frame);
                if !first_frame_seen || lost_its_place {
                    job.router.request_key_frame();
                }
            }
            if last_disk_check.elapsed() >= DISK_CHECK {
                last_disk_check = Instant::now();
                let free = free_space(job);
                if policy::must_stop_recording(free) {
                    tracing::error!(?free, "disk space is low; stopping the recording");
                    self.cause = StopCause::DiskLow;
                    tell(
                        &job.results,
                        Msg::RecordingEnded {
                            id: job.id,
                            cause: self.cause,
                        },
                    );
                    return Some(self.stop_at(job, qpc_ticks()));
                }
            }
        }
    }

    fn stop_at(&self, job: &Job, at_qpc: i64) -> i64 {
        let cut = Cut::at(job.timeline.stamp(at_qpc));
        job.router.stop_recording(job.id, cut);
        tracing::info!(id = job.id, ?cut, cause = ?self.cause, "recording stopping");
        cut.end_pts()
    }
}

const INTERRUPTED: &str =
    "Recording interrupted (the PC went to sleep or the video stream stopped for a long time)";

/// What the user is told about a recording that is done, if anything. Every text names what
/// really happened; `None` is the ordinary stop.
pub fn user_message(done: &Done, continued: Continued) -> Option<String> {
    let text = match &done.outcome {
        Outcome::NotStarted(error) => match error {
            StartError::NoVideoStream => {
                "Recording not started: video capture has not started yet.".to_owned()
            }
            StartError::Folder(error) => format!(
                "Recording not started: the folder could not be created ({}: {error}).",
                done.dir.display()
            ),
            StartError::DiskFull => "Recording not started: not enough free disk space.".to_owned(),
            StartError::File(error) => {
                format!("Recording not started: the file could not be created ({error}).")
            }
            StartError::StreamsChanging => {
                "Recording not started: the video stream was being restarted. Try again.".to_owned()
            }
        },
        Outcome::Panicked => {
            "An unexpected error occurred during the recording (details in the log file)."
                .to_owned()
        }
        Outcome::Finished(Ok(summary)) => return saved_message(done.cause, summary, continued),
        Outcome::Finished(Err(rc_mux::Error::NoVideo)) => {
            return no_video_message(done.cause, done.ran_for, continued);
        }
        Outcome::Finished(Err(rc_mux::Error::Unfinalized { source, .. })) => format!(
            "The recording file could not be finished ({source}). The part written is kept and \
             will be repaired when the app restarts."
        ),
        Outcome::Finished(Err(rc_mux::Error::FinishTimeout)) => {
            "The disk is not responding: the recording file could not be finished. It will be \
             repaired when the app restarts."
                .to_owned()
        }
        Outcome::Finished(Err(error)) => {
            format!("The recording did not finish properly ({error}).")
        }
    };
    Some(text)
}

/// The file was finished and is playable.
fn saved_message(
    cause: StopCause,
    summary: &RecordingSummary,
    continued: Continued,
) -> Option<String> {
    // What the writer itself ran into is the most specific truth.
    let text = match (summary.end, cause) {
        (RecordingEnd::WriteFailed, _) | (_, StopCause::Ended(Ended::WriterStopped)) => {
            match &summary.write_error {
                Some(error) => format!(
                    "Could not write to the recording file ({error}): recording stopped, the \
                     part written was saved."
                ),
                None => "Could not write to the recording file: recording stopped, the part written was saved."
                    .to_owned(),
            }
        }
        (RecordingEnd::QueueFull, _) | (_, StopCause::Ended(Ended::QueueFull)) => {
            "The disk could not keep up: recording stopped, the part written was saved.".to_owned()
        }
        (RecordingEnd::Discontinuity, _)
        | (_, StopCause::Ended(Ended::Gap | Ended::Discontinuity)) => {
            format!("{INTERRUPTED}: the part before the interruption was saved.")
        }
        (_, StopCause::Ended(Ended::PacketsLost)) => {
            "The recording engine did not deliver the video in time: recording stopped, the part \
             up to that point was saved."
                .to_owned()
        }
        (_, StopCause::Ended(Ended::StreamReplaced)) => match continued {
            Continued::InNewFile => {
                "The video encoder was restarted: recording continues in a new file.".to_owned()
            }
            Continued::No => {
                "The video encoder was restarted: recording stopped and saved.".to_owned()
            }
        },
        (_, StopCause::AudioArrived) => {
            "Audio capture started: recording continues in a new file with audio.".to_owned()
        }
        (_, StopCause::DiskLow) => "Disk space is running low: recording stopped and saved.".to_owned(),
        (_, StopCause::EngineRestarted) => {
            "The recording engine was restarted: recording stopped and saved.".to_owned()
        }
        (RecordingEnd::Finished, StopCause::User | StopCause::Shutdown) => return None,
    };
    Some(text)
}

/// Not one frame reached the file, and the (empty) file was removed.
fn no_video_message(cause: StopCause, ran_for: Duration, continued: Continued) -> Option<String> {
    let text = match cause {
        // The new file carries on; the empty one is not worth a word.
        StopCause::Ended(Ended::StreamReplaced) | StopCause::AudioArrived
            if continued == Continued::InNewFile =>
        {
            return None;
        }
        StopCause::Ended(Ended::QueueFull) => {
            "The disk could not keep up: recording stopped, no file was saved.".to_owned()
        }
        StopCause::Ended(Ended::WriterStopped) => {
            "Could not write to the recording file: recording stopped, no file was saved.".to_owned()
        }
        StopCause::Ended(Ended::Gap | Ended::Discontinuity) => {
            format!("{INTERRUPTED}: no file was saved.")
        }
        StopCause::DiskLow => "Disk space is running low: recording stopped, no file was saved.".to_owned(),
        _ if ran_for > NO_VIDEO_IS_A_FAILURE_AFTER => {
            "No video was received during the recording: no file was saved (details in the log file)."
                .to_owned()
        }
        _ => "The recording was too short: it stopped before any video arrived, no file was saved.".to_owned(),
    };
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(end: RecordingEnd, write_error: Option<&str>) -> RecordingSummary {
        RecordingSummary {
            path: PathBuf::from(r"D:\V\a.mp4"),
            duration: Duration::from_secs(10),
            video_frames: 600,
            audio_frames: 469,
            bytes: 1,
            stopped_early: end != RecordingEnd::Finished,
            end,
            audio_duration: Duration::from_secs(10),
            dropped_video: 0,
            dropped_audio: 0,
            silent_audio_frames: 0,
            write_error: write_error.map(str::to_owned),
        }
    }

    fn done(cause: StopCause, outcome: Outcome, ran_for: Duration) -> Done {
        Done {
            id: 1,
            dir: PathBuf::from(r"D:\V"),
            cause,
            outcome,
            ran_for,
        }
    }

    fn saved(cause: StopCause, end: RecordingEnd) -> Option<String> {
        let outcome = Outcome::Finished(Ok(summary(end, None)));
        user_message(
            &done(cause, outcome, Duration::from_secs(10)),
            Continued::No,
        )
    }

    fn empty(cause: StopCause, ran_for: Duration, continued: Continued) -> Option<String> {
        let outcome = Outcome::Finished(Err(rc_mux::Error::NoVideo));
        user_message(&done(cause, outcome, ran_for), continued)
    }

    #[test]
    fn an_ordinary_stop_says_nothing() {
        assert_eq!(saved(StopCause::User, RecordingEnd::Finished), None);
        assert_eq!(saved(StopCause::Shutdown, RecordingEnd::Finished), None);
    }

    #[test]
    fn every_other_end_names_its_real_cause() {
        let ended = |why| StopCause::Ended(why);
        let text = |cause, end| saved(cause, end).unwrap();
        // A slow disk, whoever noticed first.
        for message in [
            text(ended(Ended::QueueFull), RecordingEnd::QueueFull),
            text(ended(Ended::QueueFull), RecordingEnd::Finished),
            text(StopCause::User, RecordingEnd::QueueFull),
        ] {
            assert!(
                message.starts_with("The disk could not keep up"),
                "{message}"
            );
        }
        // A hole in the timeline is not a disk problem, whichever side saw it.
        for message in [
            text(ended(Ended::Gap), RecordingEnd::Finished),
            text(ended(Ended::Discontinuity), RecordingEnd::Discontinuity),
            text(StopCause::User, RecordingEnd::Discontinuity),
        ] {
            assert!(message.starts_with("Recording interrupted"), "{message}");
            assert!(!message.contains("isk"), "{message}");
        }
        assert!(
            text(ended(Ended::PacketsLost), RecordingEnd::Finished)
                .contains("did not deliver the video in time")
        );
        assert!(
            text(StopCause::DiskLow, RecordingEnd::Finished)
                .starts_with("Disk space is running low")
        );
        assert!(
            text(StopCause::EngineRestarted, RecordingEnd::Finished)
                .starts_with("The recording engine was restarted")
        );
        assert!(
            text(ended(Ended::StreamReplaced), RecordingEnd::Finished)
                .ends_with("recording stopped and saved.")
        );
    }

    #[test]
    fn a_write_error_is_quoted() {
        let outcome = Outcome::Finished(Ok(summary(
            RecordingEnd::WriteFailed,
            Some("There is not enough space on the disk. (os error 112)"),
        )));
        let message = user_message(
            &done(
                StopCause::Ended(Ended::WriterStopped),
                outcome,
                Duration::from_secs(9),
            ),
            Continued::No,
        )
        .unwrap();
        assert!(message.contains("os error 112"), "{message}");
        assert!(message.starts_with("Could not write to the recording file"));
        // The writer's reason wins over a stop that came at the same time.
        assert!(
            saved(StopCause::User, RecordingEnd::WriteFailed)
                .unwrap()
                .starts_with("Could not write to the recording file")
        );
    }

    #[test]
    fn a_recording_that_moved_to_a_new_file_says_so_once() {
        let outcome = Outcome::Finished(Ok(summary(RecordingEnd::Finished, None)));
        let replaced = done(
            StopCause::Ended(Ended::StreamReplaced),
            outcome,
            Duration::from_secs(10),
        );
        assert!(
            user_message(&replaced, Continued::InNewFile)
                .unwrap()
                .ends_with("continues in a new file.")
        );
        // Nothing had reached the old file yet: the new one simply carries on.
        assert_eq!(
            empty(
                StopCause::Ended(Ended::StreamReplaced),
                Duration::from_secs(1),
                Continued::InNewFile
            ),
            None
        );
    }

    #[test]
    fn a_file_without_a_single_frame_is_never_silent() {
        let short = Duration::from_millis(300);
        let long = Duration::from_secs(3600);
        // The first packet overflowed the writer's queue: a slow disk, and no file.
        let overflow = empty(StopCause::Ended(Ended::QueueFull), short, Continued::No).unwrap();
        assert_eq!(
            overflow,
            "The disk could not keep up: recording stopped, no file was saved."
        );
        assert!(
            empty(StopCause::User, short, Continued::No)
                .unwrap()
                .starts_with("The recording was too short")
        );
        // Hours of "recording" without a picture are a failure, not a short recording.
        assert!(
            empty(StopCause::User, long, Continued::No)
                .unwrap()
                .starts_with("No video was received during the recording")
        );
        assert!(
            empty(StopCause::Ended(Ended::Gap), long, Continued::No)
                .unwrap()
                .starts_with("Recording interrupted")
        );
    }

    #[test]
    fn a_recording_that_did_not_begin_says_why() {
        let not_started = |error| {
            user_message(
                &done(StopCause::User, Outcome::NotStarted(error), Duration::ZERO),
                Continued::No,
            )
            .unwrap()
        };
        assert!(not_started(StartError::DiskFull).contains("not enough free disk space"));
        assert!(not_started(StartError::NoVideoStream).contains("has not started yet"));
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "x");
        assert!(not_started(StartError::Folder(denied)).contains(r"D:\V"));
        assert!(
            not_started(StartError::File(rc_mux::Error::Stopped))
                .contains("the file could not be created")
        );
    }

    #[test]
    fn a_file_that_could_not_be_finished_is_promised_a_repair() {
        let unfinalized = rc_mux::Error::Unfinalized {
            path: PathBuf::from(r"D:\V\a.mp4"),
            source: std::io::Error::other("disk full"),
        };
        for error in [unfinalized, rc_mux::Error::FinishTimeout] {
            let message = user_message(
                &done(
                    StopCause::User,
                    Outcome::Finished(Err(error)),
                    Duration::from_secs(5),
                ),
                Continued::No,
            )
            .unwrap();
            assert!(message.contains("will be repaired"), "{message}");
        }
    }
}
