//! The clip writer: one thread (`rc-clip`) that writes clips to disk, one after the other.
//!
//! The controller decides when a clip is cut and takes the snapshot (references to the
//! packets, no copying); this thread does everything that touches the disk: creating the
//! folder, choosing a name nothing else has, checking the free space and writing the file.
//!
//! One at a time, on purpose: a ten-minute clip is several gigabytes written and synced in
//! one go, and several of those at once would starve a running recording's writer of the disk.
//! It also makes the free-space check mean something. The queue is short; a clip that does not
//! fit is refused with a message instead of piling up memory.
//!
//! The thread's first job, once per process, is to repair what an earlier run left behind
//! ([`ClipWriter::recover`]).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use rc_mux::{ClipAudio, ClipSummary, RecordingFile, Recovery};

use super::policy;
use super::real::{Msg, Names, tell};
use super::router::Snapshot;
use super::sys;

/// Clips that may wait for the writer, the one being written not counted.
pub const QUEUE: usize = 4;

/// A clip to write; everything in it was decided when it was cut.
#[derive(Debug)]
pub struct ClipJob {
    pub snapshot: Snapshot,
    pub dir: PathBuf,
    /// File name without extension.
    pub stem: String,
    /// How long after the key press the clip was cut.
    pub waited: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error("nothing is buffered yet")]
    NothingBuffered,
    #[error("the folder {} cannot be created: {source}", dir.display())]
    Folder {
        dir: PathBuf,
        source: std::io::Error,
    },
    #[error("not enough free disk space for a clip of {bytes} bytes")]
    DiskFull { bytes: u64 },
    #[error("too many clips are waiting to be written")]
    Busy,
    #[error("the engine was restarted before the clip was cut")]
    EngineRestarted,
    #[error(transparent)]
    Mux(#[from] rc_mux::Error),
    #[error("the clip writer panicked")]
    Panicked,
}

impl ClipError {
    /// What the user is told.
    pub fn user_message(&self) -> String {
        match self {
            Self::NothingBuffered => "Clip not saved: nothing has been captured yet.".into(),
            Self::Folder { dir, .. } => format!(
                "Clip not saved: the folder could not be created ({}).",
                dir.display()
            ),
            Self::DiskFull { .. } => "Clip not saved: not enough free disk space.".into(),
            Self::Busy => "Clip not saved: earlier clips are still being written to disk.".into(),
            Self::EngineRestarted => "Clip not saved: the recording engine was restarted.".into(),
            Self::Mux(rc_mux::Error::Io(error)) => {
                format!("Clip not saved: the file could not be written ({error}).")
            }
            Self::Mux(rc_mux::Error::ClipNotRenamed { part, .. }) => format!(
                "Clip written but not given its final name (another program is holding the file): {}",
                part.display()
            ),
            Self::Mux(_) | Self::Panicked => "Clip not saved (details in the log file).".into(),
        }
    }
}

/// The result of one clip job.
#[derive(Debug)]
pub struct Done {
    pub result: Result<(PathBuf, ClipSummary), ClipError>,
}

enum Work {
    Recover { clips: PathBuf, recordings: PathBuf },
    Clip(Box<ClipJob>),
}

/// Handle to the clip writer thread. The thread ends when the handle is dropped and the clip
/// it is writing is done.
#[derive(Debug)]
pub struct ClipWriter {
    tx: SyncSender<Work>,
}

impl ClipWriter {
    pub fn spawn(results: SyncSender<Msg>, names: Names) -> std::io::Result<Self> {
        // One more slot than clips, for the recovery job.
        let (tx, rx) = mpsc::sync_channel(QUEUE + 1);
        thread::Builder::new()
            .name("rc-clip".into())
            .spawn(move || run(&rx, &results, &names))?;
        Ok(Self { tx })
    }

    /// Queues the start-up repairs: half-written clips in `clips` are removed (complete ones
    /// get their name), and recordings in `recordings` that were never finished are finished.
    pub fn recover(&self, clips: PathBuf, recordings: PathBuf) {
        if self
            .tx
            .try_send(Work::Recover { clips, recordings })
            .is_err()
        {
            tracing::warn!("the clip writer is not running; nothing is repaired");
        }
    }

    /// Queues a clip without waiting.
    ///
    /// # Errors
    /// [`ClipError::Busy`] when the queue is full, [`ClipError::Panicked`] when the thread is
    /// gone.
    pub fn submit(&self, job: ClipJob) -> Result<(), ClipError> {
        self.tx
            .try_send(Work::Clip(Box::new(job)))
            .map_err(|error| match error {
                TrySendError::Full(_) => ClipError::Busy,
                TrySendError::Disconnected(_) => ClipError::Panicked,
            })
    }
}

fn run(work: &Receiver<Work>, results: &SyncSender<Msg>, names: &Names) {
    while let Ok(work) = work.recv() {
        match work {
            Work::Recover { clips, recordings } => {
                // The panic hook has logged a panic; the thread must go on to write clips.
                if catch_unwind(AssertUnwindSafe(|| recover(&clips, &recordings, results))).is_err()
                {
                    tracing::error!("repairing files of an earlier run panicked");
                }
            }
            Work::Clip(job) => {
                let result = catch_unwind(AssertUnwindSafe(|| write(&job, names)))
                    .unwrap_or(Err(ClipError::Panicked));
                // The snapshot pins the packets' memory: let go before waiting to report.
                drop(job);
                tell(results, Msg::ClipDone(Done { result }));
            }
        }
    }
}

fn write(job: &ClipJob, names: &Names) -> Result<(PathBuf, ClipSummary), ClipError> {
    let clip = &job.snapshot.clip;
    let (Some(first), Some(last)) = (clip.video.first(), clip.video.last()) else {
        return Err(ClipError::NothingBuffered);
    };
    std::fs::create_dir_all(&job.dir).map_err(|source| ClipError::Folder {
        dir: job.dir.clone(),
        source,
    })?;
    // A hole in the audio (the audio stage was restarted) is filled with silence by the muxer.
    let audio = match &job.snapshot.audio {
        Some(config) if !clip.audio.is_empty() => Some(ClipAudio {
            config,
            packets: &clip.audio,
        }),
        _ => None,
    };
    let bytes: u64 = clip
        .video
        .iter()
        .chain(&clip.audio)
        .map(|packet| u64::try_from(packet.data.len()).unwrap_or(u64::MAX))
        .sum();
    if !policy::clip_fits(sys::free_space(&job.dir), bytes) {
        return Err(ClipError::DiskFull { bytes });
    }

    let path = names.reserve(&job.dir, &job.stem);
    let written = rc_mux::write_clip_file(&path, &job.snapshot.video, &clip.video, audio);
    names.release(&path);
    let summary = written?;
    tracing::info!(
        duration = ?summary.duration,
        video_frames = summary.video_frames,
        audio_frames = summary.audio_frames,
        silent_audio_frames = summary.silent_audio_frames,
        bytes = summary.bytes,
        waited = ?job.waited,
        // The measurement tools map file time back to the clock with these.
        first_video_pts = first.pts,
        last_video_pts = last.pts,
        path = %path.display(),
        "clip saved"
    );
    Ok((path, summary))
}

fn is_mp4(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
}

/// `dir` itself and the folders directly inside it (one per game, and `Desktop`): files from
/// before the per-game folders sit at the top, newer ones one level down.
fn with_subfolders(dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![dir.to_path_buf()];
    match std::fs::read_dir(dir) {
        Ok(entries) => dirs.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        ),
        // Usually: the folder does not exist yet.
        Err(error) => tracing::debug!(dir = %dir.display(), %error, "folder not read"),
    }
    dirs
}

/// Repairs what a run that was killed left behind, in the clips and recordings folders and the
/// per-game folders inside them. Files that are in use (another instance is writing them) or
/// that this application did not write are left alone.
fn recover(clips: &Path, recordings: &Path, results: &SyncSender<Msg>) {
    for dir in with_subfolders(clips) {
        sweep_clips(&dir);
    }
    for dir in with_subfolders(recordings) {
        repair_recordings(&dir, results);
    }
}

fn sweep_clips(clips: &Path) {
    match rc_mux::sweep_partial_clips(clips) {
        Ok(swept) => {
            if !(swept.finished.is_empty() && swept.removed.is_empty() && swept.kept.is_empty()) {
                tracing::info!(
                    finished = ?swept.finished,
                    removed = ?swept.removed,
                    kept = ?swept.kept,
                    "clips left by an earlier run"
                );
            }
        }
        // Usually: the folder does not exist yet.
        Err(error) => tracing::debug!(dir = %clips.display(), %error, "clip folder not swept"),
    }
}

fn repair_recordings(recordings: &Path, results: &SyncSender<Msg>) {
    let entries = match std::fs::read_dir(recordings) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(dir = %recordings.display(), %error, "recordings folder not read");
            return;
        }
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if !is_mp4(&path)
            || !matches!(
                rc_mux::inspect_recording(&path),
                Ok(RecordingFile::Unfinished)
            )
        {
            continue;
        }
        match rc_mux::recover(&path) {
            Ok(Recovery::Recovered(recovered)) => {
                tracing::info!(path = %path.display(), ?recovered, "unfinished recording repaired");
                tell(
                    results,
                    Msg::Recovered {
                        path,
                        duration: recovered.duration,
                    },
                );
            }
            Ok(Recovery::Empty) => match std::fs::remove_file(&path) {
                Ok(()) => {
                    tracing::info!(path = %path.display(), "empty unfinished recording removed");
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "empty recording not removed");
                }
            },
            Ok(Recovery::AlreadyFinished) => {}
            // In use by another instance, or damaged beyond telling: not touched.
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "unfinished recording left as it is");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_errors_have_user_messages() {
        assert!(
            ClipError::NothingBuffered
                .user_message()
                .starts_with("Clip not saved")
        );
        assert!(
            ClipError::DiskFull { bytes: 1 }
                .user_message()
                .contains("not enough free disk space")
        );
        assert!(
            ClipError::Busy
                .user_message()
                .contains("still being written")
        );
        let denied = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied");
        assert!(
            ClipError::Mux(rc_mux::Error::Io(denied()))
                .user_message()
                .contains("access denied")
        );
        let folder = ClipError::Folder {
            dir: PathBuf::from(r"Z:\Clips"),
            source: denied(),
        };
        assert!(folder.user_message().contains(r"Z:\Clips"));
        // A clip that is complete but kept its temporary name is not reported as lost.
        let unnamed = ClipError::Mux(rc_mux::Error::ClipNotRenamed {
            part: PathBuf::from(r"D:\K\a.mp4.part"),
            path: PathBuf::from(r"D:\K\a.mp4"),
            source: denied(),
        });
        assert!(unnamed.user_message().starts_with("Clip written"));
        assert!(unnamed.user_message().contains("a.mp4.part"));
    }

    #[test]
    fn subfolders_are_listed_after_the_folder() {
        let root = std::env::temp_dir().join(format!("rc-subfolders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(with_subfolders(&root), vec![root.clone()]);
        std::fs::create_dir_all(root.join("Desktop")).unwrap();
        std::fs::create_dir_all(root.join("Icy Tower")).unwrap();
        std::fs::write(root.join("Desktop 2026-12-12 10-00-00.mp4"), b"").unwrap();
        let mut found = with_subfolders(&root);
        found.sort();
        assert_eq!(
            found,
            vec![root.clone(), root.join("Desktop"), root.join("Icy Tower")]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_mp4_files_are_looked_at() {
        assert!(is_mp4(Path::new(r"D:\V\a.mp4")));
        assert!(is_mp4(Path::new(r"D:\V\a.MP4")));
        assert!(!is_mp4(Path::new(r"D:\V\a.mp4.part")));
        assert!(!is_mp4(Path::new(r"D:\V\mp4")));
    }
}
