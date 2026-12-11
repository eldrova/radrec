//! Crash-safe recording writer ("hybrid MP4").
//!
//! # File layout
//!
//! While recording:
//!
//! ```text
//! ftyp | free(16) | moov(init, mvex) | moof mdat | moof mdat | ...
//! ```
//!
//! This is an ordinary fragmented MP4. Each fragment (about one second) is
//! assembled in a reusable buffer (`moof`, `mdat` header and payloads; one
//! memory copy of the payload), written with a single `write` call and then
//! synced to disk (`sync_data`). A killed process therefore never leaves a
//! `moof` without its data, and after a power loss everything up to the last
//! synced fragment is on disk. The init `moov` is written together with the
//! first fragment.
//!
//! On a clean finish a regular `moov` with the full sample index (64-bit
//! chunk offsets when needed) is appended and synced, then the 16-byte
//! `free` box is overwritten in one write with a 64-bit `mdat` header that
//! spans everything from itself to the new `moov`:
//!
//! ```text
//! ftyp | mdat( init moov, moof, mdat, moof, mdat, ... ) | moov
//! ```
//!
//! Readers now see a regular MP4 whose media data happens to contain the
//! fragment headers as unused bytes. The switch is a single 16-byte write in
//! the first disk sector, so the file is valid in either form at any moment.
//!
//! # Threading and back-pressure
//!
//! [`RecordingWriter::push`] never blocks and never touches the disk: it
//! hands the packet to a bounded queue drained by the writer's own thread.
//! If the disk cannot keep up and the queue reaches its packet or byte limit,
//! `push` returns [`Error::QueueFull`], the writer stops accepting packets
//! (dropping packets would corrupt the video until the next key frame and
//! shift the audio), writes out everything already queued, and the recording
//! ends there; [`RecordingWriter::finish`] still produces a complete file.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rc_core::{AudioTrackConfig, Packet, VideoTrackConfig};

mod recorder;

use recorder::Recorder;

use crate::aac;
use crate::boxes::{BoxBuf, len64};
use crate::mp4::{self, TrackIndex};
use crate::{Error, ticks_to_duration, video_sequence_header};

/// Tuning of a [`RecordingWriter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingOptions {
    /// Target fragment length. Each fragment is synced to disk, so this is
    /// roughly how much a crash can lose (plus whatever is still queued).
    pub fragment_duration: Duration,
    /// Payload bytes the queue may hold before the recording is stopped.
    pub max_queue_bytes: u64,
    /// Packets the queue may hold (the queue's slots are allocated once).
    pub max_queue_packets: usize,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            fragment_duration: Duration::from_secs(1),
            // About 100 s of 80 Mbit/s video.
            max_queue_bytes: 1 << 30,
            // About 2.5 minutes of 60 video + 47 audio packets per second.
            max_queue_packets: 16_384,
        }
    }
}

/// Health of a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingState {
    Running,
    /// The queue overflowed; no more packets are accepted.
    Overrun,
    /// Writing failed (for example the disk is full); the file is valid up
    /// to the last complete fragment.
    Failed,
    /// Finished cleanly.
    Finished,
}

impl RecordingState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Running,
            1 => Self::Overrun,
            2 => Self::Failed,
            _ => Self::Finished,
        }
    }
    fn to_u8(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Overrun => 1,
            Self::Failed => 2,
            Self::Finished => 3,
        }
    }
}

/// Live figures for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingStats {
    pub state: RecordingState,
    /// Payload bytes waiting in the queue.
    pub queued_bytes: u64,
    /// Bytes on disk.
    pub written_bytes: u64,
    /// Video duration written to disk.
    pub duration_written: Duration,
}

/// The result of a finished recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingSummary {
    pub path: PathBuf,
    pub duration: Duration,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub bytes: u64,
    /// `true` if the queue overflowed and the recording ended early.
    pub stopped_early: bool,
}

#[derive(Debug)]
struct Shared {
    state: AtomicU8,
    queued_bytes: AtomicU64,
    written_bytes: AtomicU64,
    written_ticks: AtomicU64,
}

impl Shared {
    fn state(&self) -> RecordingState {
        RecordingState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Moves from `Running` to `to`; other states are final.
    fn leave_running(&self, to: RecordingState) {
        // Failure means the state already left `Running`, which is final.
        let _ = self.state.compare_exchange(
            RecordingState::Running.to_u8(),
            to.to_u8(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

#[derive(Debug)]
enum Msg {
    Packet(Packet),
    Finish,
}

/// Writes one recording on its own thread. See the module docs.
#[derive(Debug)]
pub struct RecordingWriter {
    tx: Option<SyncSender<Msg>>,
    thread: Option<JoinHandle<Result<RecordingSummary, Error>>>,
    shared: Arc<Shared>,
    max_queue_bytes: u64,
    video_timescale: u32,
}

const SLOT_LEN: usize = 16;

impl RecordingWriter {
    /// Creates `path` (truncating it), writes the file header and starts the
    /// writer thread.
    ///
    /// The first video packet pushed should be a key frame; video before the
    /// first key frame is dropped. Timestamps are rebased so the first video
    /// frame is at zero; audio is aligned to it as described in the crate
    /// docs.
    ///
    /// # Errors
    /// Invalid track configs, or I/O errors creating the file.
    pub fn create(
        path: &Path,
        video: VideoTrackConfig,
        audio: Option<AudioTrackConfig>,
        options: RecordingOptions,
    ) -> Result<Self, Error> {
        let sequence_header = video_sequence_header(&video)?;
        if let Some(a) = &audio {
            aac::checked_asc(a)?;
        }
        if options.max_queue_packets == 0 {
            return Err(Error::InvalidConfig("recording queue has no slots"));
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        let mut out = file;
        let mut header = BoxBuf::new();
        mp4::write_ftyp(&mut header, &[b"isom", b"iso6", b"iso2", b"av01", b"mp41"])?;
        let slot_pos = len64(header.len());
        // Placeholder that becomes the 64-bit `mdat` header on finish.
        header.u32(16);
        header.bytes(b"free");
        header.u64(0);
        out.write_all(header.as_slice())?;
        out.sync_all()?;

        let fragment_ticks = i64::try_from(
            options.fragment_duration.as_nanos() * u128::from(video.timescale) / 1_000_000_000,
        )
        .unwrap_or(i64::MAX)
        .max(1);
        let shared = Arc::new(Shared {
            state: AtomicU8::new(RecordingState::Running.to_u8()),
            queued_bytes: AtomicU64::new(0),
            written_bytes: AtomicU64::new(len64(header.len())),
            written_ticks: AtomicU64::new(0),
        });
        let video_timescale = video.timescale;
        let recorder = Recorder {
            path: path.to_path_buf(),
            out,
            frag: Vec::new(),
            pos: len64(header.len()),
            slot_pos,
            video,
            sequence_header,
            audio,
            fragment_ticks,
            v0: None,
            window: None,
            audio_base: None,
            pending_video: VecDeque::new(),
            pending_audio: VecDeque::new(),
            pre_audio: VecDeque::new(),
            last_video_pts: None,
            last_audio: None,
            first_audio_written: None,
            v_index: TrackIndex::default(),
            a_index: TrackIndex::default(),
            sequence: 1,
            init_written: false,
            buf: BoxBuf::new(),
            frag_video: Vec::new(),
            frag_audio: Vec::new(),
            skipped_before_key: 0,
            shared: Arc::clone(&shared),
        };
        let (tx, rx) = mpsc::sync_channel(options.max_queue_packets);
        let thread_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rc-mux-recording".into())
            .spawn(move || run(recorder, &rx, &thread_shared))?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            shared,
            max_queue_bytes: options.max_queue_bytes,
            video_timescale,
        })
    }

    /// Queues one packet. Never blocks and never does disk I/O.
    ///
    /// # Errors
    /// [`Error::QueueFull`] if the disk cannot keep up (the recording is
    /// stopped; call [`Self::finish`]), [`Error::Stopped`] if the writer
    /// failed or was finished.
    pub fn push(&self, packet: Packet) -> Result<(), Error> {
        match self.shared.state() {
            RecordingState::Running => {}
            RecordingState::Overrun => return Err(Error::QueueFull),
            RecordingState::Failed | RecordingState::Finished => return Err(Error::Stopped),
        }
        let tx = self.tx.as_ref().ok_or(Error::Stopped)?;
        let len = len64(packet.data.len());
        let queued = self.shared.queued_bytes.fetch_add(len, Ordering::AcqRel) + len;
        if queued > self.max_queue_bytes {
            self.shared.queued_bytes.fetch_sub(len, Ordering::AcqRel);
            self.shared.leave_running(RecordingState::Overrun);
            return Err(Error::QueueFull);
        }
        match tx.try_send(Msg::Packet(packet)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.shared.queued_bytes.fetch_sub(len, Ordering::AcqRel);
                self.shared.leave_running(RecordingState::Overrun);
                Err(Error::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.shared.queued_bytes.fetch_sub(len, Ordering::AcqRel);
                Err(Error::Stopped)
            }
        }
    }

    /// Current state and progress.
    #[must_use]
    pub fn stats(&self) -> RecordingStats {
        RecordingStats {
            state: self.shared.state(),
            queued_bytes: self.shared.queued_bytes.load(Ordering::Acquire),
            written_bytes: self.shared.written_bytes.load(Ordering::Acquire),
            duration_written: ticks_to_duration(
                self.shared.written_ticks.load(Ordering::Acquire),
                self.video_timescale,
            ),
        }
    }

    /// Writes everything queued, the full index, and turns the file into a
    /// regular MP4. Blocks until done.
    ///
    /// # Errors
    /// The first error the writer thread hit, [`Error::NoVideo`] if no key
    /// frame was ever pushed, or [`Error::WriterPanicked`].
    pub fn finish(mut self) -> Result<RecordingSummary, Error> {
        if let Some(tx) = self.tx.take()
            && tx.send(Msg::Finish).is_err()
        {
            // The thread is gone; `join` below reports why.
            tracing::debug!("recording: writer thread exited before finish");
        }
        let thread = self.thread.take().ok_or(Error::Stopped)?;
        thread.join().map_err(|_| Error::WriterPanicked)?
    }
}

impl Drop for RecordingWriter {
    /// Dropping without [`RecordingWriter::finish`] closes the queue; the
    /// writer thread still finishes the file in the background.
    fn drop(&mut self) {
        self.tx.take();
    }
}

fn run(mut rec: Recorder, rx: &Receiver<Msg>, shared: &Shared) -> Result<RecordingSummary, Error> {
    let mut failure: Option<Error> = None;
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Packet(packet) => {
                shared
                    .queued_bytes
                    .fetch_sub(len64(packet.data.len()), Ordering::AcqRel);
                if failure.is_some() {
                    continue;
                }
                if let Err(e) = rec.push(packet) {
                    tracing::error!(error = %e, "recording: writing failed");
                    shared.leave_running(RecordingState::Failed);
                    failure = Some(e);
                }
            }
            Msg::Finish => break,
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    match rec.finish() {
        Ok(summary) => {
            shared.leave_running(RecordingState::Finished);
            tracing::info!(path = %summary.path.display(), duration = ?summary.duration, "recording finished");
            Ok(summary)
        }
        Err(e) => {
            tracing::error!(error = %e, "recording: finishing failed");
            shared.leave_running(RecordingState::Failed);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip() {
        for s in [
            RecordingState::Running,
            RecordingState::Overrun,
            RecordingState::Failed,
            RecordingState::Finished,
        ] {
            assert_eq!(RecordingState::from_u8(s.to_u8()), s);
        }
    }
}
