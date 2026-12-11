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
//! A recording that was never finished (the process was killed, the power
//! failed, the disk filled up) keeps the first layout. Most players read it
//! up to the last complete fragment, but not all of them and not after every
//! kind of damage to the tail; [`crate::recover`] turns it into the second
//! layout, and [`crate::inspect_recording`] tells the two apart.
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
//!
//! # What ends a recording early, and what does not
//!
//! * A **timeline break** ends it: a video key frame that is not after the
//!   previous video packet (the pipeline restarted its clock) or a video
//!   packet more than [`MAX_GAP`] after the previous one. `push` returns
//!   [`Error::Discontinuity`] for that packet and every later one, the state
//!   becomes [`RecordingState::Discontinuity`], and `finish` finalises what
//!   came before. The caller starts a new recording for what follows.
//! * A **write error** (disk full, device gone) ends it: the state becomes
//!   [`RecordingState::Failed`], `push` returns [`Error::Stopped`], and
//!   `finish` finalises everything up to the last fragment that reached the
//!   disk, giving up the newest fragments if that is what it takes to fit
//!   the index.
//! * A **bad packet** does not: it is dropped and counted. If it was a video
//!   packet with a damaged frame, video is dropped up to the next key frame
//!   (the frame before the damage stays on screen meanwhile) and the
//!   recording carries on. A video packet with no frame in it, a video
//!   packet that is not a key frame and does not advance, and an audio
//!   packet that does not advance are dropped without further effect.
//! * A **missing frame** (the encoder dropped one) or a **hole in the
//!   audio** does not: the previous frame lasts longer, and the audio hole
//!   is filled with silent frames.
//!
//! [`RecordingSummary`] says which of these happened.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_core::{AudioTrackConfig, Packet, Track, VideoTrackConfig};

pub(crate) mod finalize;
mod marks;
mod recorder;

use recorder::Recorder;

use crate::aac;
use crate::boxes::{BoxBuf, len64};
use crate::mp4::{self, TrackIndex};
use crate::{Error, ticks_to_duration, video_sequence_header};

/// The longest step between two consecutive video packets that a recording
/// treats as one timeline. A dropped frame or a stall of the pipeline stays
/// below it and is recorded as a longer frame; a longer step is a break and
/// ends the recording (see the module docs). Same value as `rc-replay`'s.
pub const MAX_GAP: Duration = Duration::from_secs(5);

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
    /// The video timeline restarted or jumped; no more packets are accepted.
    /// Finish this recording and start a new one.
    Discontinuity,
}

impl RecordingState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Running,
            1 => Self::Overrun,
            2 => Self::Failed,
            4 => Self::Discontinuity,
            _ => Self::Finished,
        }
    }
    fn to_u8(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Overrun => 1,
            Self::Failed => 2,
            Self::Finished => 3,
            Self::Discontinuity => 4,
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
    /// Packets dropped so far because they could not be used (see the module
    /// docs); packets refused by `push` with an error are not counted.
    pub dropped_packets: u64,
    /// Video is being dropped until the next key frame (after a damaged
    /// packet, or before the first key frame). Ask the encoder for one.
    pub waiting_for_key_frame: bool,
}

/// Why a recording ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingEnd {
    /// The caller finished it; everything pushed is in the file.
    Finished,
    /// The queue overflowed (disk too slow); the file ends there.
    QueueFull,
    /// The video timeline restarted or jumped; the file ends before that.
    Discontinuity,
    /// Writing failed; the file ends with the last fragment that reached
    /// the disk (see [`RecordingSummary::write_error`]).
    WriteFailed,
}

/// The result of a finished recording: a regular MP4 at `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingSummary {
    pub path: PathBuf,
    /// Duration of the video, which is the duration of the file.
    pub duration: Duration,
    pub video_frames: u64,
    /// Audio frames stored, including silent ones.
    pub audio_frames: u64,
    pub bytes: u64,
    /// `true` if the recording does not hold everything up to the moment it
    /// was finished: `end` is not [`RecordingEnd::Finished`].
    pub stopped_early: bool,
    /// Why the recording ended.
    pub end: RecordingEnd,
    /// How long the audio plays. Equal to `duration` when audio up to the
    /// end of the video was pushed before finishing; shorter by what was
    /// missing otherwise. Zero without an audio track.
    pub audio_duration: Duration,
    /// Video packets dropped: damaged ones, those after a damaged one up to
    /// the next key frame, packets without a frame, packets that did not
    /// advance, and video before the first key frame.
    pub dropped_video: u64,
    /// Audio packets dropped: ones that did not advance, or that followed a
    /// hole too long to fill.
    pub dropped_audio: u64,
    /// Silent frames stored where audio was missing; included in
    /// `audio_frames`.
    pub silent_audio_frames: u64,
    /// The write error that ended the recording, if one did.
    pub write_error: Option<String>,
}

/// How [`RecordingWriter::finish_with`] ends a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FinishOptions {
    /// End the recording at this instant (video timescale, same clock as the
    /// packets' `pts`): video frames that start at or after it are left out
    /// and the audio ends where the last frame kept ends. `None` keeps
    /// everything that was pushed.
    pub end: Option<i64>,
    /// Give up waiting for the writer thread after this long and return
    /// [`Error::FinishTimeout`]. `None` waits as long as it takes.
    pub timeout: Option<Duration>,
}

const NO_PTS: i64 = i64::MIN;

#[derive(Debug)]
struct Shared {
    state: AtomicU8,
    queued_bytes: AtomicU64,
    written_bytes: AtomicU64,
    written_ticks: AtomicU64,
    dropped: AtomicU64,
    waiting_for_key: AtomicBool,
    /// `pts` of the newest video packet pushed, or [`NO_PTS`]. Written only
    /// by the thread that pushes video.
    last_video_pts: AtomicI64,
    /// Video packets dropped in `push` itself (not key frames, not advancing).
    dropped_in_push: AtomicU64,
    /// [`FinishOptions::end`], or [`NO_PTS`]. Set before the queue is closed.
    finish_end: AtomicI64,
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

/// Lets one log line through per second and counts the rest. `push` runs on
/// real-time threads and a broken stream can make every packet a candidate
/// for a warning.
#[derive(Debug)]
pub(crate) struct LogLimiter {
    created: Instant,
    /// Milliseconds since `created` of the last line, plus one; zero: never.
    last: AtomicU64,
    skipped: AtomicU64,
}

impl LogLimiter {
    pub(crate) fn new() -> Self {
        Self {
            created: Instant::now(),
            last: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
        }
    }

    /// `Some(lines skipped since the last one)` if a line may be written.
    pub(crate) fn pass(&self) -> Option<u64> {
        let now = u64::try_from(self.created.elapsed().as_millis())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1);
        let last = self.last.load(Ordering::Relaxed);
        let due = last == 0 || now.saturating_sub(last) >= 1_000;
        if due
            && self
                .last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            Some(self.skipped.swap(0, Ordering::Relaxed))
        } else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

/// Writes one recording on its own thread. See the module docs.
#[derive(Debug)]
pub struct RecordingWriter {
    tx: Option<SyncSender<Packet>>,
    done: Option<Receiver<Result<RecordingSummary, Error>>>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    max_queue_bytes: u64,
    video_timescale: u32,
    max_gap_ticks: i64,
    log: LogLimiter,
}

pub(crate) const SLOT_LEN: usize = 16;

/// Opens the new recording file. It must not exist yet, and while it is
/// open nothing else may write to it (so [`crate::recover`] cannot be run by
/// mistake on a recording that is still going); reading it is allowed.
fn create_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

impl RecordingWriter {
    /// Creates `path`, writes the file header and starts the writer thread.
    /// The file must not exist: an existing file is never overwritten.
    ///
    /// The first video packet pushed should be a key frame; video before the
    /// first key frame is dropped. Timestamps are rebased so the first video
    /// frame is at zero; audio is aligned to it as described in the crate
    /// docs.
    ///
    /// # Errors
    /// Invalid track configs, or I/O errors creating the file
    /// ([`std::io::ErrorKind::AlreadyExists`] if it is already there).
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
        let mut header = BoxBuf::new();
        mp4::write_ftyp(&mut header, &mp4::RECORDING_BRANDS)?;
        let slot_pos = len64(header.len());
        // Placeholder that becomes the 64-bit `mdat` header on finish.
        header.u32(16);
        header.bytes(b"free");
        header.u64(0);

        let mut out = create_file(path)?;
        let started = (|| {
            out.write_all(header.as_slice())?;
            out.sync_all()
        })();
        if let Err(e) = started {
            drop(out);
            recorder::remove_empty(path);
            return Err(Error::Io(e));
        }

        let fragment_ticks = duration_ticks(options.fragment_duration, video.timescale).max(1);
        let max_gap_ticks = duration_ticks(MAX_GAP, video.timescale);
        let shared = Arc::new(Shared {
            state: AtomicU8::new(RecordingState::Running.to_u8()),
            queued_bytes: AtomicU64::new(0),
            written_bytes: AtomicU64::new(len64(header.len())),
            written_ticks: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            waiting_for_key: AtomicBool::new(true),
            last_video_pts: AtomicI64::new(NO_PTS),
            dropped_in_push: AtomicU64::new(0),
            finish_end: AtomicI64::new(NO_PTS),
        });
        let video_timescale = video.timescale;
        let silent = audio.as_ref().and_then(aac::silent_frame);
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
            audio_time: 0,
            pending_video: VecDeque::new(),
            pending_audio: VecDeque::new(),
            pre_audio: VecDeque::new(),
            last_video_pts: None,
            last_audio: None,
            first_audio_pts: None,
            v_index: TrackIndex::default(),
            a_index: TrackIndex::default(),
            sequence: 1,
            init_written: false,
            buf: BoxBuf::new(),
            frag_video: Vec::new(),
            frag_audio: Vec::new(),
            marks: VecDeque::new(),
            waiting_for_key: false,
            silent,
            silent_frames: 0,
            dropped_video: 0,
            dropped_audio: 0,
            write_error: None,
            log: LogLimiter::new(),
            shared: Arc::clone(&shared),
        };
        let (tx, rx) = mpsc::sync_channel(options.max_queue_packets);
        // One message, so the thread never waits on it.
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let thread_shared = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name("rc-mux-recording".into())
            .spawn(move || {
                let result = run(recorder, &rx, &thread_shared);
                if done_tx.send(result).is_err() {
                    tracing::debug!("recording: the writer was dropped unfinished");
                }
            });
        let thread = match spawned {
            Ok(thread) => thread,
            Err(e) => {
                // The closure, and with it the open file, is gone.
                recorder::remove_empty(path);
                return Err(Error::Io(e));
            }
        };
        Ok(Self {
            tx: Some(tx),
            done: Some(done_rx),
            thread: Some(thread),
            shared,
            max_queue_bytes: options.max_queue_bytes,
            video_timescale,
            max_gap_ticks,
            log: LogLimiter::new(),
        })
    }

    /// Queues one packet. Never blocks and never does disk I/O.
    ///
    /// Video packets must come from one thread (audio may come from
    /// another). A video packet that is not a key frame and does not advance
    /// the timeline is dropped and counted, and `Ok` is returned.
    ///
    /// # Errors
    /// * [`Error::Discontinuity`]: the video timeline restarted or jumped at
    ///   this packet (see the module docs). It and everything after it is
    ///   refused; call [`Self::finish`] and start a new recording.
    /// * [`Error::QueueFull`]: the disk cannot keep up; the recording is
    ///   stopped, call [`Self::finish`].
    /// * [`Error::Stopped`]: writing failed or the recording was finished;
    ///   call [`Self::finish`] to finalise what was written.
    pub fn push(&self, packet: Packet) -> Result<(), Error> {
        match self.shared.state() {
            RecordingState::Running => {}
            RecordingState::Overrun => return Err(Error::QueueFull),
            RecordingState::Discontinuity => return Err(Error::Discontinuity),
            RecordingState::Failed | RecordingState::Finished => return Err(Error::Stopped),
        }
        if packet.track == Track::Video && !self.video_continues(&packet)? {
            return Ok(());
        }
        let tx = self.tx.as_ref().ok_or(Error::Stopped)?;
        let len = len64(packet.data.len());
        let queued = self.shared.queued_bytes.fetch_add(len, Ordering::AcqRel) + len;
        if queued > self.max_queue_bytes {
            self.shared.queued_bytes.fetch_sub(len, Ordering::AcqRel);
            self.shared.leave_running(RecordingState::Overrun);
            return Err(Error::QueueFull);
        }
        match tx.try_send(packet) {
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

    /// Checks a video packet against the previous one. `Ok(true)`: queue it;
    /// `Ok(false)`: drop it; `Err`: the timeline broke.
    fn video_continues(&self, packet: &Packet) -> Result<bool, Error> {
        let previous = self.shared.last_video_pts.load(Ordering::Relaxed);
        if previous != NO_PTS {
            let restarted = packet.pts <= previous;
            if restarted && !packet.is_sync() {
                self.shared.dropped_in_push.fetch_add(1, Ordering::Relaxed);
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                if let Some(skipped) = self.log.pass() {
                    tracing::warn!(
                        pts = packet.pts,
                        previous,
                        skipped,
                        "recording: dropping video packet that does not advance"
                    );
                }
                return Ok(false);
            }
            if restarted || packet.pts.saturating_sub(previous) > self.max_gap_ticks {
                self.shared.leave_running(RecordingState::Discontinuity);
                tracing::warn!(
                    pts = packet.pts,
                    previous,
                    restarted,
                    "recording: the video timeline broke; the recording ends here"
                );
                return Err(Error::Discontinuity);
            }
        }
        self.shared
            .last_video_pts
            .store(packet.pts, Ordering::Relaxed);
        Ok(true)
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
            dropped_packets: self.shared.dropped.load(Ordering::Relaxed),
            waiting_for_key_frame: self.shared.waiting_for_key.load(Ordering::Relaxed),
        }
    }

    /// Writes everything queued, the full index, and turns the file into a
    /// regular MP4. Blocks until the writer thread is done, however long the
    /// disk takes; it never waits for room in the queue.
    ///
    /// Whatever happened while recording, this finalises what reached the
    /// file and reports it in the summary ([`RecordingSummary::end`],
    /// `dropped_*`, `write_error`).
    ///
    /// # Errors
    /// * [`Error::NoVideo`]: no key frame was ever written. The file, which
    ///   held nothing but a header, has been removed.
    /// * [`Error::Unfinalized`]: the index could not be written. The file is
    ///   left as a fragmented MP4, complete up to its last fragment; run
    ///   [`crate::recover`] on it later.
    /// * [`Error::WriterPanicked`].
    pub fn finish(self) -> Result<RecordingSummary, Error> {
        self.finish_with(FinishOptions::default())
    }

    /// Like [`Self::finish`], but the recording ends at the instant `end`
    /// (video timescale) on both tracks: video frames that start at or after
    /// it are left out, even if they were already written, and the audio
    /// ends where the last frame kept ends.
    ///
    /// Audio arrives later than video, so to get audio right up to `end` the
    /// caller keeps pushing until audio up to `end` has been pushed and only
    /// then calls this; the video pushed in the meantime is trimmed here.
    ///
    /// # Errors
    /// As [`Self::finish`]; [`Error::NoVideo`] also if no frame starts
    /// before `end`.
    pub fn finish_at(self, end: i64) -> Result<RecordingSummary, Error> {
        self.finish_with(FinishOptions {
            end: Some(end),
            timeout: None,
        })
    }

    /// [`Self::finish`] with every option; see [`FinishOptions`].
    ///
    /// # Errors
    /// As [`Self::finish`], and [`Error::FinishTimeout`] if the writer thread
    /// is not done within `options.timeout`. The thread then carries on by
    /// itself and still finishes the file if the disk lets it.
    pub fn finish_with(mut self, options: FinishOptions) -> Result<RecordingSummary, Error> {
        if let Some(end) = options.end {
            self.shared.finish_end.store(end, Ordering::Release);
        }
        // Closing the queue is the signal to finish: it needs no free slot,
        // so it cannot block behind a stalled disk.
        self.tx.take();
        let done = self.done.take().ok_or(Error::Stopped)?;
        let result = match options.timeout {
            None => done.recv().map_err(|_| Error::WriterPanicked)?,
            Some(timeout) => match done.recv_timeout(timeout) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => {
                    tracing::error!(
                        ?timeout,
                        "recording: the writer thread did not finish in time; leaving it to it"
                    );
                    self.thread.take();
                    return Err(Error::FinishTimeout);
                }
                Err(RecvTimeoutError::Disconnected) => return Err(Error::WriterPanicked),
            },
        };
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            return Err(Error::WriterPanicked);
        }
        result
    }
}

impl Drop for RecordingWriter {
    /// Dropping without [`RecordingWriter::finish`] closes the queue; the
    /// writer thread still finishes the file in the background.
    fn drop(&mut self) {
        self.tx.take();
    }
}

fn duration_ticks(duration: Duration, timescale: u32) -> i64 {
    i64::try_from(duration.as_nanos() * u128::from(timescale) / 1_000_000_000).unwrap_or(i64::MAX)
}

fn run(
    mut rec: Recorder,
    rx: &Receiver<Packet>,
    shared: &Shared,
) -> Result<RecordingSummary, Error> {
    // Ends when the queue is closed (finish or drop) and drained.
    while let Ok(packet) = rx.recv() {
        shared
            .queued_bytes
            .fetch_sub(len64(packet.data.len()), Ordering::AcqRel);
        rec.push(packet);
    }
    let end = Some(shared.finish_end.load(Ordering::Acquire)).filter(|end| *end != NO_PTS);
    match rec.finish(end) {
        Ok(summary) => {
            shared.leave_running(RecordingState::Finished);
            tracing::info!(
                path = %summary.path.display(),
                duration = ?summary.duration,
                end = ?summary.end,
                dropped_video = summary.dropped_video,
                dropped_audio = summary.dropped_audio,
                "recording finished"
            );
            Ok(summary)
        }
        Err(e) => {
            if matches!(e, Error::NoVideo) {
                tracing::info!("recording: nothing was recorded; the empty file was removed");
            } else {
                tracing::error!(error = %e, "recording: finishing failed");
            }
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
            RecordingState::Discontinuity,
        ] {
            assert_eq!(RecordingState::from_u8(s.to_u8()), s);
        }
    }

    #[test]
    fn log_limiter_passes_once_a_second() {
        let limiter = LogLimiter::new();
        assert_eq!(limiter.pass(), Some(0));
        for _ in 0..500 {
            assert_eq!(limiter.pass(), None);
        }
        assert_eq!(limiter.skipped.load(Ordering::Relaxed), 500);
    }
}
