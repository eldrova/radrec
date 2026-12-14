//! The compression itself: decode on the GPU, encode again with the hardware encoder, write the
//! new file with the source's audio copied as it is.
//!
//! One thread does everything. Decoded frames stay on the graphics card: the decoder's output
//! is copied into a pooled NV12 texture and that texture is the encoder's input. The encoder
//! answers with one packet per frame, in order; `rc_mux::VideoReplacement` collects them and
//! writes the file once the last one is in.
//!
//! A smaller copy is AV1 at the source's size. A copy for X is H.264, scaled down by its
//! encoder ([`super::x`]); everything else is the same.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rc_amf::{AmfRuntime, Av1Encoder, FrameType, H264Encoder};
use rc_capture::GraphicsDevice;
use rc_core::{Packet, SyncPoint, VideoTrackConfig};
use rc_mux::{Flow, FrameInfo, H264Video, VideoReplacement};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use super::decode::{Decoder, Next};
use super::goal::Goal;
use super::level;
use crate::editor::mf::MfThread;

/// A temporal unit without a frame: one temporal delimiter OBU.
const NO_FRAME: [u8; 2] = [0x12, 0x00];
/// Share of the progress bar the encoding takes; writing the file is the rest.
const ENCODE_SHARE: f32 = 0.97;
/// A decoded frame belongs to the source frame whose start is within this of its time.
const HALF_FRAME: Duration = Duration::from_micros(8_334);

/// Why a compression did not produce a file.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cancelled")]
    Cancelled,
    /// The new video is not at least a tenth smaller than the source's: nothing was written.
    #[error("the result would not be smaller")]
    NotSmaller,
    #[error(transparent)]
    Mux(rc_mux::Error),
    #[error("{0:#}")]
    Other(#[from] anyhow::Error),
}

impl From<rc_mux::Error> for Error {
    fn from(error: rc_mux::Error) -> Self {
        match error {
            rc_mux::Error::Cancelled => Self::Cancelled,
            other => Self::Mux(other),
        }
    }
}

/// How far a compression is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// 0.0 to 1.0 over the whole job.
    pub fraction: f32,
    /// Frames encoded so far, of `frames`.
    pub done: usize,
    pub frames: usize,
}

/// What a compression wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub frames: usize,
    pub duration: Duration,
    /// Size of the new file.
    pub bytes: u64,
    /// Size of the source file.
    pub source_bytes: u64,
    pub elapsed: Duration,
}

/// Frames per second the compressor encodes at most while the recorder runs. The recorder's
/// encoder shares the graphics card's one media engine and must get its 60 frames a second
/// on time; see [`Pace`].
const SHARED_FPS: u32 = 40;
/// How often the compressor looks whether the recorder runs, in frames.
const PACE_CHECK_FRAMES: u64 = 30;

/// Holds the compressor back while the recorder is running.
///
/// Unpaced (about 57 frames a second on a 293 Mbit/s clip, bounded by decoding), a compression made
/// the recorder beside it drop 111 frames in 52 s as "encoder overloaded" (2026-12-13, replay
/// buffer at Extreme). Held to 40, 30 or 20 frames a second the recorder dropped none, was never
/// delayed and never found the encoder's input full.
#[derive(Debug)]
struct Pace {
    interval: Option<Duration>,
    next: Instant,
}

impl Pace {
    fn new() -> Self {
        Self {
            interval: Self::interval(),
            next: Instant::now(),
        }
    }

    /// The time between two frames now: `None` while the recorder is not running.
    fn interval() -> Option<Duration> {
        #[cfg(feature = "diagnostics")]
        if let Some(fps) = std::env::var("RC_COMPRESS_FPS")
            .ok()
            .and_then(|text| text.parse::<u32>().ok())
        {
            return (fps > 0).then(|| Duration::from_secs(1) / fps);
        }
        crate::ipc::find_background().map(|_| Duration::from_secs(1) / SHARED_FPS)
    }

    /// Waits until the next frame may be submitted. `submitted` frames have been so far.
    fn wait(&mut self, submitted: u64) {
        if submitted.is_multiple_of(PACE_CHECK_FRAMES) {
            self.interval = Self::interval();
        }
        let Some(interval) = self.interval else {
            return;
        };
        let now = Instant::now();
        if self.next > now {
            std::thread::sleep(self.next - now);
        }
        // Never ahead of now: time lost elsewhere is not made up in a burst.
        self.next = self.next.max(now) + interval;
    }
}

/// What became of a source frame, in order, until its packet has been stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Submitted to the encoder: its packet is still to come.
    Encoding,
    /// The decoder gave no picture for it: the frame before lasts longer.
    Missing,
}

/// The source frame a picture decoded at `time` belongs to, not before `from`. `None`: it
/// belongs to none (earlier than `from`, or past the end).
fn frame_at(frames: &[FrameInfo], from: usize, time: Duration) -> Option<usize> {
    let distance = |i: usize| frames.get(i).map(|f| f.start.abs_diff(time));
    let mut best = from;
    let mut best_distance = distance(from)?;
    while let Some(next) = distance(best + 1) {
        if next >= best_distance {
            break;
        }
        best += 1;
        best_distance = next;
    }
    (best_distance <= HALF_FRAME).then_some(best)
}

/// A re-encode loses a little quality, so it must pay: the new video has to be at least a
/// tenth smaller than the source's.
const fn worth_it(new_bytes: u64, source_bytes: u64) -> bool {
    (new_bytes as u128) * 10 < (source_bytes as u128) * 9
}

/// Frames encoded before the sizes are first compared (two key-frame distances), and how
/// often after that.
const SIZE_CHECK_AFTER: usize = 600;

/// The hardware encoder of a job: AV1 for a smaller copy, H.264 for X.
#[derive(Debug)]
enum Encoder {
    Av1(Av1Encoder),
    H264(H264Encoder),
}

/// What the muxer needs to know about the stream an [`Encoder`] made.
#[derive(Debug)]
enum Stream {
    Av1(VideoTrackConfig),
    H264(H264Video),
}

impl Encoder {
    fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_index: u64,
        keep_alive: Box<dyn Send>,
    ) -> Result<(), rc_amf::Error> {
        match self {
            Self::Av1(encoder) => encoder.submit(texture, frame_index, FrameType::Auto, keep_alive),
            Self::H264(encoder) => encoder.submit(texture, frame_index, keep_alive),
        }
    }

    fn poll(&mut self) -> Result<Option<Packet>, rc_amf::Error> {
        match self {
            Self::Av1(encoder) => encoder.poll(),
            Self::H264(encoder) => encoder.poll(),
        }
    }

    fn finish(&mut self) -> Result<Vec<Packet>, rc_amf::Error> {
        match self {
            Self::Av1(encoder) => encoder.finish(),
            Self::H264(encoder) => encoder.finish(),
        }
    }

    fn ignored_settings(&self) -> &[&'static str] {
        match self {
            Self::Av1(encoder) => encoder.ignored_settings(),
            Self::H264(encoder) => encoder.ignored_settings(),
        }
    }

    fn stream(&self) -> Stream {
        match self {
            Self::Av1(encoder) => Stream::Av1(encoder.video_track_config()),
            Self::H264(encoder) => {
                let config = encoder.config();
                Stream::H264(H264Video {
                    width: config.width,
                    height: config.height,
                    color: config.color,
                })
            }
        }
    }
}

/// The packets of the encoder go to the file in the order of the source frames.
#[derive(Debug)]
struct Sink {
    replacement: VideoReplacement,
    goal: Goal,
    slots: VecDeque<Slot>,
    /// Bytes of the packets stored so far.
    new_bytes: u64,
    /// `source_bytes[n]`: size of the source's first `n` frames.
    source_bytes: Vec<u64>,
}

impl Sink {
    /// Stores what needs no packet at the front of the queue.
    fn skip_missing(&mut self) -> Result<(), Error> {
        while self.slots.front() == Some(&Slot::Missing) {
            self.slots.pop_front();
            match self.goal {
                Goal::Smaller(_) => self.replacement.push(&NO_FRAME, SyncPoint::No)?,
                Goal::X(_) => self.replacement.skip()?,
            }
        }
        Ok(())
    }

    fn take(&mut self, packet: &Packet) -> Result<(), Error> {
        self.skip_missing()?;
        if self.slots.pop_front() != Some(Slot::Encoding) {
            return Err(
                anyhow::anyhow!("the encoder returned more frames than it was given").into(),
            );
        }
        match self.goal {
            Goal::Smaller(_) => self.replacement.push(&packet.data, packet.sync)?,
            Goal::X(_) => self.replacement.push_h264(&packet.data, packet.sync)?,
        }
        self.new_bytes += packet.data.len() as u64;
        Ok(())
    }

    /// Whether the job is pointless unless the file gets smaller. A copy for X is made to be
    /// accepted there, whatever its size.
    fn must_shrink(&self) -> bool {
        matches!(self.goal, Goal::Smaller(_))
    }

    /// Stops a job that is not making the file smaller, as soon as that shows.
    fn check_size(&self) -> Result<(), Error> {
        if !self.must_shrink() {
            return Ok(());
        }
        let done = self.replacement.pushed();
        let source = self.source_bytes.get(done).copied().unwrap_or(u64::MAX);
        if done >= SIZE_CHECK_AFTER && !worth_it(self.new_bytes, source) {
            tracing::info!(
                done,
                new = self.new_bytes,
                source,
                "not getting smaller; stopped"
            );
            return Err(Error::NotSmaller);
        }
        Ok(())
    }

    fn drain(&mut self, encoder: &mut Encoder) -> Result<(), Error> {
        while let Some(packet) = encoder.poll().context("reading from the encoder")? {
            self.take(&packet)?;
        }
        Ok(())
    }
}

/// Makes the copy of `src` that `goal` names as the new file `dst`. `src` is only read; nothing
/// is ever overwritten. `progress` is called often; returning [`Flow::Stop`] ends the job with
/// [`Error::Cancelled`] and leaves no file behind.
pub fn compress(
    src: &Path,
    dst: &Path,
    goal: Goal,
    progress: &mut dyn FnMut(Progress) -> Flow,
) -> Result<Summary, Error> {
    let started = Instant::now();
    let index = rc_mux::read_index(src)?;
    let frames = index.frames.len();
    let mut source_bytes = Vec::with_capacity(frames + 1);
    source_bytes.push(0u64);
    let mut total = 0u64;
    for frame in &index.frames {
        total += u64::from(frame.size);
        source_bytes.push(total);
    }
    let mut sink = Sink {
        replacement: VideoReplacement::start(src, dst)?,
        goal,
        slots: VecDeque::new(),
        new_bytes: 0,
        source_bytes,
    };

    let _media_foundation = MfThread::start()?;
    let graphics = GraphicsDevice::new().context("creating the Direct3D device")?;
    let runtime = AmfRuntime::load().context("loading the AMF runtime")?;
    let mut encoder = match goal {
        Goal::Smaller(level) => {
            let mut config = level::encoder_config(level);
            config.width = index.width;
            config.height = index.height;
            Encoder::Av1(
                Av1Encoder::new(&runtime, graphics.device(), &config)
                    .context("creating the AV1 encoder")?,
            )
        }
        Goal::X(account) => {
            let config = account.encoder_config(index.width, index.height);
            Encoder::H264(
                H264Encoder::new(&runtime, graphics.device(), &config)
                    .context("creating the H.264 encoder")?,
            )
        }
    };
    if !encoder.ignored_settings().is_empty() {
        tracing::warn!(settings = ?encoder.ignored_settings(), "encoder ignored optional settings");
    }
    let mut decoder = Decoder::open(src, &graphics, index.width, index.height)?;
    tracing::info!(src = %src.display(), frames, ?goal, "compressing");

    let mut report = |sink: &Sink, share: f32| -> Result<(), Error> {
        sink.check_size()?;
        let done = sink.replacement.pushed();
        // Frame counts are far below 2^24: exact in f32.
        #[expect(clippy::cast_precision_loss, reason = "a progress fraction")]
        let fraction = share * (done as f32 / frames.max(1) as f32);
        match progress(Progress {
            fraction,
            done,
            frames,
        }) {
            Flow::Continue => Ok(()),
            Flow::Stop => Err(Error::Cancelled),
        }
    };

    // The source frame the next decoded picture is expected to belong to.
    let mut next_frame = 0usize;
    let mut submitted = 0u64;
    let mut pace = Pace::new();
    loop {
        sink.drain(&mut encoder)?;
        report(&sink, ENCODE_SHARE)?;
        let frame = match decoder.next()? {
            Next::Frame(frame) => frame,
            Next::PoolFull => {
                // The encoder lets go of a texture when it hands out a packet.
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            Next::End => break,
        };
        let Some(at) = frame_at(&index.frames, next_frame, frame.time) else {
            tracing::warn!(time = ?frame.time, next_frame, "decoded picture belongs to no frame; left out");
            continue;
        };
        if at > next_frame {
            tracing::warn!(
                from = next_frame,
                to = at,
                "no picture decoded for some frames"
            );
        }
        sink.slots
            .extend(std::iter::repeat_n(Slot::Missing, at - next_frame));
        sink.slots.push_back(Slot::Encoding);
        next_frame = at + 1;
        pace.wait(submitted);
        loop {
            let keep_alive = Box::new(Arc::clone(&frame.texture));
            match encoder.submit(&frame.texture, submitted, keep_alive) {
                Ok(()) => break,
                // Its input is full: take what it has finished and offer the frame again.
                Err(rc_amf::Error::Overloaded { .. }) => {
                    sink.drain(&mut encoder)?;
                    report(&sink, ENCODE_SHARE)?;
                }
                Err(error) => return Err(anyhow::Error::new(error).context("encoding").into()),
            }
        }
        submitted += 1;
    }
    for packet in encoder.finish().context("finishing the encode")? {
        sink.take(&packet)?;
    }
    sink.slots.extend(std::iter::repeat_n(
        Slot::Missing,
        frames - next_frame.min(frames),
    ));
    sink.skip_missing()?;
    report(&sink, ENCODE_SHARE)?;
    if sink.must_shrink() && !worth_it(sink.new_bytes, total) {
        return Err(Error::NotSmaller);
    }

    let stream = encoder.stream();
    drop(decoder);
    drop(encoder);
    let done = sink.replacement.pushed();
    let mut writing = |fraction: f32| {
        progress(Progress {
            fraction: ENCODE_SHARE + (1.0 - ENCODE_SHARE) * fraction,
            done,
            frames,
        })
    };
    let written = match &stream {
        Stream::Av1(video) => sink.replacement.finish(video, &mut writing)?,
        Stream::H264(video) => sink.replacement.finish_h264(video, &mut writing)?,
    };
    let summary = Summary {
        frames: written.frames,
        duration: written.duration,
        bytes: written.bytes,
        source_bytes: written.source_bytes,
        elapsed: started.elapsed(),
    };
    tracing::info!(?summary, dst = %dst.display(), "compressed");
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(starts_ms: &[u64]) -> Vec<FrameInfo> {
        starts_ms
            .iter()
            .map(|&ms| FrameInfo {
                start: Duration::from_millis(ms),
                sync: true,
                size: 1,
            })
            .collect()
    }

    #[test]
    fn a_result_must_be_a_tenth_smaller() {
        assert!(worth_it(899, 1000));
        assert!(!worth_it(900, 1000));
        assert!(!worth_it(1500, 1000));
        assert!(!worth_it(0, 0));
        assert!(worth_it(u64::MAX / 2, u64::MAX));
    }

    #[test]
    fn decoded_pictures_find_their_frames() {
        // Frame 2 lasts two frame times (the encoder dropped one).
        let f = frames(&[0, 17, 33, 67, 83]);
        let at = |from, ms| frame_at(&f, from, Duration::from_millis(ms));
        assert_eq!(at(0, 0), Some(0));
        assert_eq!(at(1, 17), Some(1));
        assert_eq!(at(1, 16), Some(1));
        // A picture the decoder skipped leaves a gap.
        assert_eq!(at(1, 33), Some(2));
        assert_eq!(at(3, 83), Some(4));
        // Earlier than expected, between frames, or past the end: none.
        assert_eq!(at(2, 0), None);
        assert_eq!(at(2, 50), None);
        assert_eq!(at(4, 120), None);
        assert_eq!(at(5, 83), None);
    }
}
