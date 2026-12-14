//! Lossless trimming of finished clips and recordings.
//!
//! [`read_index`] lists the frames of a file and [`trim_file`] writes one or
//! more ranges of them, joined in order, to a new file. Nothing is re-encoded:
//! every kept video and audio sample is copied byte for byte, with its
//! duration, and both sample descriptions are copied as they are. The result
//! is a fast-start MP4 (`ftyp`, `moov`, `mdat`), laid out like a clip, that
//! carries the creation time of the source: a copy still says when it was
//! recorded.
//!
//! Every range starts on a key frame and ends on any frame. A key frame
//! refers to nothing before it and nothing after the end of a range is
//! needed by the frames in it, so the ranges join without a seam in the
//! picture. No edit list hides video, so every player shows the same frames,
//! including the ones that ignore edit lists.
//!
//! Audio follows the rule of the writers (see the crate docs, "Timing"): the
//! track starts with the AAC packet that holds the sound of the first kept
//! frame, its edit list starts the presentation at exactly that sample, and it
//! ends with the video. The position of that sound is taken from the edit list
//! of the source, so a trimmed file is as well aligned as the source was.
//!
//! Where two ranges join, the audio is cut between whole packets (the track
//! stays one run of packets under one edit, which is all that every player
//! handles). The packet boundary nearest to the joint is used on both sides,
//! each time measured from the start of the file, so the sound of every range
//! is within half a packet of its picture (10.7 ms at 48 kHz) however many
//! ranges there are. The first packet after a joint is decoded without the
//! one that preceded it in the source, as the first packet of any file is.

mod replace;
mod source;

#[cfg(test)]
mod tests;

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_core::{SyncPoint, Track, rescale};

pub use self::replace::{H264Video, ReplaceSummary, VideoReplacement};

use self::source::{Source, SourceSample, SourceTrack};
use crate::boxes::len64;
use crate::clip::{self, PlanChunk, Sample, TrackSpec};
use crate::mp4::{self, Created, Edit, SampleEntry};
use crate::{Error, clip_part_path, share_read_only, ticks_to_duration, timing};

/// What [`read_index`] found in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaIndex {
    pub width: u32,
    pub height: u32,
    /// Every video frame in presentation order.
    pub frames: Vec<FrameInfo>,
    /// Presentation duration of the video (end of the last frame).
    pub duration: Duration,
    pub has_audio: bool,
    pub file_size: u64,
}

/// One video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInfo {
    /// Presentation start of this frame, from 0.
    pub start: Duration,
    /// Key frame (sync sample): a trim may start here.
    pub sync: bool,
    /// Size of the sample in bytes.
    pub size: u32,
}

/// Inclusive frame indices into [`MediaIndex::frames`]. `first` must be a sync
/// frame. Several ranges are given in the order of the source and must not
/// overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrimRange {
    pub first: usize,
    pub last: usize,
}

/// What [`trim_file`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrimSummary {
    pub frames: usize,
    pub duration: Duration,
    /// Size of the new file.
    pub bytes: u64,
}

/// Answer of the progress callback of [`trim_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Stop,
}

/// Reads the index of a finished clip or recording. Only the boxes are read,
/// not the media data.
///
/// # Errors
/// * [`Error::Unfinished`]: a recording that is still being written or was
///   never finished.
/// * [`Error::Unsupported`]: not a file this crate wrote.
/// * [`Error::Damaged`]: cut short, or the index is inconsistent.
/// * [`Error::Io`]: the file could not be read.
pub fn read_index(path: &Path) -> Result<MediaIndex, Error> {
    let source = source::open(path)?;
    let timescale = source.video.timescale;
    let mut time = 0u64;
    let frames = source
        .video
        .samples
        .iter()
        .map(|s| {
            let start = ticks_to_duration(time, timescale);
            time += u64::from(s.duration);
            FrameInfo {
                start,
                sync: s.sync == SyncPoint::Yes,
                size: s.size,
            }
        })
        .collect();
    Ok(MediaIndex {
        width: source.width,
        height: source.height,
        frames,
        duration: ticks_to_duration(time, timescale),
        has_audio: source.audio.is_some(),
        file_size: source.file_size,
    })
}

/// Writes the frames of `ranges`, one range after the other, with their
/// audio, to `dst`. `src` is only read.
///
/// The file is written as `<dst>.part`, synced and renamed, and the sample
/// data is streamed, so the source may be of any size. `progress` is called
/// with a value from 0.0 to 1.0; if it returns [`Flow::Stop`] the `.part` file
/// is removed and [`Error::Cancelled`] returned.
///
/// # Errors
/// * Everything [`read_index`] reports about `src`.
/// * [`Error::InvalidRange`]: no range, `last` before `first`, past the last
///   frame, `first` is not a key frame, or a range starts before the end of
///   the one in front of it.
/// * [`Error::Exists`]: `dst` or its `.part` file is already there (so `dst`
///   can never be `src`). Nothing was overwritten.
/// * [`Error::Cancelled`], [`Error::Io`]: the `.part` file is removed.
/// * [`Error::ClipNotRenamed`]: the new file is complete under its `.part`
///   name but could not be renamed.
pub fn trim_file(
    src: &Path,
    dst: &Path,
    ranges: &[TrimRange],
    progress: &mut dyn FnMut(f32) -> Flow,
) -> Result<TrimSummary, Error> {
    let mut source = source::open(src)?;
    let plan = plan(&source, ranges)?;
    refuse_existing(dst)?;

    let part = clip_part_path(dst);
    let mut progress = Progress::new(progress, plan.payload);
    progress.report(0)?;
    let file = create_part(&part)?;
    // From here on the `.part` file is ours to remove.
    let written = write_part(&mut source.file, file, &plan, &mut progress)
        .and_then(|()| refuse_existing(dst));
    if let Err(e) = written {
        // Best effort: the error being returned matters more.
        if let Err(e) = fs::remove_file(&part) {
            tracing::warn!(path = %part.display(), error = %e, "trim: could not remove partial file");
        }
        return Err(e);
    }
    if let Err(error) = clip::rename_with_retry(&part, dst) {
        tracing::error!(
            part = %part.display(),
            path = %dst.display(),
            %error,
            "trim: written but could not be renamed; keeping the .part file"
        );
        return Err(Error::ClipNotRenamed {
            part,
            path: dst.to_path_buf(),
            source: error,
        });
    }
    let summary = TrimSummary {
        frames: plan.frames,
        duration: ticks_to_duration(plan.video_duration, source.video.timescale),
        bytes: len64(plan.head.len()) + plan.payload,
    };
    tracing::info!(
        path = %dst.display(),
        ranges = ranges.len(),
        frames = summary.frames,
        bytes = summary.bytes,
        "trim written"
    );
    Ok(summary)
}

fn refuse_existing(path: &Path) -> Result<(), Error> {
    if path.try_exists()? {
        return Err(Error::Exists(path.to_path_buf()));
    }
    Ok(())
}

/// Creates the temporary file, which must not exist: it is never allowed to
/// replace anything (the source could be called `<dst>.part`). While it is
/// being written nothing else may write, rename or delete it.
fn create_part(part: &Path) -> Result<File, Error> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    share_read_only(&mut options)
        .open(part)
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => Error::Exists(PathBuf::from(part)),
            _ => Error::Io(e),
        })
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// The new file, decided before anything is written.
#[derive(Debug)]
struct Plan {
    /// `ftyp`, `moov` and the `mdat` header.
    head: Vec<u8>,
    /// The sample data: these ranges of the source, in this order.
    runs: Vec<Run>,
    payload: u64,
    frames: usize,
    video_duration: u64,
}

/// A contiguous range of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    offset: u64,
    len: u64,
}

/// The frames of `ranges` in the order they are written, and where each range
/// is in the source.
fn kept_video(
    video: &SourceTrack,
    ranges: &[TrimRange],
) -> Result<(Vec<SourceSample>, Vec<VideoSpan>), Error> {
    fn ticks(samples: &[SourceSample]) -> u64 {
        samples.iter().map(|s| u64::from(s.duration)).sum()
    }
    if ranges.is_empty() {
        return Err(Error::InvalidRange("no range"));
    }
    let mut frames = Vec::new();
    let mut spans = Vec::with_capacity(ranges.len());
    // The first frame after the previous range, and its time in the source.
    let mut next = 0usize;
    let mut time = 0u64;
    for range in ranges {
        if range.last < range.first {
            return Err(Error::InvalidRange("the end is before the start"));
        }
        let skipped = video.samples.get(next..range.first).ok_or({
            if range.first < next {
                Error::InvalidRange("a range starts before the end of the one in front of it")
            } else {
                Error::InvalidRange("past the last frame")
            }
        })?;
        let kept = video
            .samples
            .get(range.first..=range.last)
            .ok_or(Error::InvalidRange("past the last frame"))?;
        if kept.first().map(|s| s.sync) != Some(SyncPoint::Yes) {
            return Err(Error::InvalidRange("the start is not a key frame"));
        }
        time += ticks(skipped);
        let duration = ticks(kept);
        spans.push(VideoSpan {
            start: time,
            duration,
            timescale: video.timescale,
        });
        time += duration;
        next = range.first + kept.len();
        frames.extend_from_slice(kept);
    }
    Ok((frames, spans))
}

fn plan(source: &Source, ranges: &[TrimRange]) -> Result<Plan, Error> {
    let video = &source.video;
    let (frames, spans) = kept_video(video, ranges)?;
    let frames = &frames[..];
    let timescale = video.timescale;
    let mut time = 0i64;
    let mut v_samples = Vec::with_capacity(frames.len());
    for s in frames {
        v_samples.push(Sample {
            size: s.size,
            duration: s.duration,
            sync: s.sync,
            chunk: clip::chunk_index(time, timescale),
        });
        time += i64::from(s.duration);
    }
    let video_duration = u64::try_from(time).map_err(|_| Error::Overflow("duration"))?;

    let audio = keep_audio(source, &spans)?;
    let a_samples = audio.as_ref().map_or(&[][..], |a| &a.samples[..]);

    let chunks = clip::chunk_plan(&v_samples, a_samples);
    let video_spec = TrackSpec {
        track_id: mp4::VIDEO_TRACK_ID,
        timescale,
        entry: SampleEntry::Copied {
            track: Track::Video,
            stsd: &video.stsd,
            tkhd_size: video.tkhd_size,
        },
        edits: vec![Edit {
            duration: video_duration,
            media_time: 0,
        }],
    };
    let audio_spec = audio.as_ref().map(KeptAudio::spec);
    let head = clip::fast_start_head(
        timescale,
        &video_spec,
        audio_spec.as_ref(),
        &chunks,
        &v_samples,
        a_samples,
        Created::At(source.created),
    )?;
    let kept_audio = audio.as_ref().map_or(&[][..], |a| &a.kept[..]);
    let runs = source_runs(&chunks, frames, kept_audio)?;
    Ok(Plan {
        head,
        payload: runs.iter().map(|r| r.len).sum(),
        runs,
        frames: frames.len(),
        video_duration,
    })
}

/// The audio of the source that plays during the kept spans of its video,
/// laid out for the new file.
#[derive(Debug)]
struct KeptAudio<'a> {
    track: &'a SourceTrack,
    /// The kept packets, in the source.
    kept: Vec<SourceSample>,
    edits: Vec<Edit>,
    /// The same packets as samples of the new file.
    samples: Vec<Sample>,
}

impl KeptAudio<'_> {
    /// The track of the new file: the source's sample description as it is.
    fn spec(&self) -> TrackSpec<'_> {
        TrackSpec {
            track_id: mp4::AUDIO_TRACK_ID,
            timescale: self.track.timescale,
            entry: SampleEntry::Copied {
                track: Track::Audio,
                stsd: &self.track.stsd,
                tkhd_size: self.track.tkhd_size,
            },
            edits: self.edits.clone(),
        }
    }
}

/// Picks the audio packets of `source` that sound during `spans`, which are
/// in the order of the source. `None` if the source has no audio or none of
/// it overlaps.
fn keep_audio<'a>(source: &'a Source, spans: &[VideoSpan]) -> Result<Option<KeptAudio<'a>>, Error> {
    let Some(a) = &source.audio else {
        return Ok(None);
    };
    let Some(timescale) = spans.first().map(|s| s.timescale) else {
        return Ok(None);
    };
    let cut = cut_audio(
        a.track.samples.iter().map(|s| s.duration),
        AudioSource {
            media_at_zero: a.media_at_zero,
            presentation_end: a.presentation_end,
            rate: a.track.timescale,
        },
        spans,
    )?;
    let Some(cut) = cut else {
        tracing::warn!("no audio overlaps the range; writing video only");
        return Ok(None);
    };
    let mut kept = Vec::new();
    for run in &cut.runs {
        let packets = a
            .track
            .samples
            .get(run.first..run.first + run.count)
            .ok_or(Error::Internal("audio cut out of range"))?;
        kept.extend_from_slice(packets);
    }
    // Chunk by the time the sound plays relative to frame zero.
    let mut samples = Vec::with_capacity(kept.len());
    let mut position = cut.media_position;
    for s in &kept {
        let rel = rescale(position - cut.target, a.track.timescale, timescale)
            .ok_or(Error::Overflow("timestamp"))?;
        samples.push(Sample {
            size: s.size,
            duration: s.duration,
            sync: SyncPoint::Yes,
            chunk: clip::chunk_index(rel, timescale),
        });
        position += i64::from(s.duration);
    }
    Ok(Some(KeptAudio {
        track: &a.track,
        kept,
        edits: cut.edits,
        samples,
    }))
}

/// The source ranges that hold the samples of `chunks`, neighbours merged.
fn source_runs(
    chunks: &[PlanChunk],
    video: &[SourceSample],
    audio: &[SourceSample],
) -> Result<Vec<Run>, Error> {
    let mut runs: Vec<Run> = Vec::new();
    for chunk in chunks {
        let samples = match chunk.track {
            Track::Video => video,
            Track::Audio => audio,
        };
        let samples = samples
            .get(chunk.first..chunk.first + chunk.count)
            .ok_or(Error::Internal("chunk plan out of range"))?;
        for s in samples {
            match runs.last_mut() {
                Some(run) if run.offset + run.len == s.offset => run.len += u64::from(s.size),
                _ => runs.push(Run {
                    offset: s.offset,
                    len: u64::from(s.size),
                }),
            }
        }
    }
    Ok(runs)
}

/// How the source audio relates to its video.
#[derive(Debug, Clone, Copy)]
struct AudioSource {
    /// Media position (samples) that plays with the first video frame of the
    /// source.
    media_at_zero: i64,
    /// Where the audio stops playing, in the movie timescale.
    presentation_end: u64,
    /// Samples per second.
    rate: u32,
}

/// One kept part of the video.
#[derive(Debug, Clone, Copy)]
struct VideoSpan {
    /// Start in the source, in `timescale` units.
    start: u64,
    duration: u64,
    timescale: u32,
}

/// Neighbouring packets of the source audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PacketRun {
    first: usize,
    count: usize,
}

/// The kept part of the audio.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioCut {
    /// The kept packets in the order they are written.
    runs: Vec<PacketRun>,
    /// Media position of the first kept packet, in the source.
    media_position: i64,
    /// Media position, in the source, that plays with the first kept frame.
    target: i64,
    edits: Vec<Edit>,
}

/// The audio of the new file while it is being picked. Its positions count
/// like the source's from the first kept packet on, so in the first span a
/// position here is the position in the source.
#[derive(Debug, Clone, Copy)]
struct Placed {
    /// The position that plays with the first frame of the new file.
    zero: i64,
    /// The position of the first kept packet.
    first: i64,
    /// Where the next kept packet goes.
    end: i64,
}

/// Picks the packets (of the given `durations`) that sound during the spans
/// of `video`, and the edit list that aligns them. `None` if there are none.
///
/// The first packet kept is the one that holds the sound of the first frame,
/// and the last one is the last that starts before the end of the video, or
/// of the source's audio where that stops earlier. In between, the packets of
/// one span end and those of the next start on the packet boundary nearest to
/// where the spans join in the new file (see the module docs).
fn cut_audio(
    durations: impl Iterator<Item = u32>,
    audio: AudioSource,
    video: &[VideoSpan],
) -> Result<Option<AudioCut>, Error> {
    let Some(timescale) = video.first().map(|v| v.timescale) else {
        return Ok(None);
    };
    let samples = |ticks: u64| -> Result<i64, Error> {
        i64::try_from(ticks)
            .ok()
            .and_then(|t| rescale(t, timescale, audio.rate))
            .ok_or(Error::Overflow("timestamp"))
    };
    let in_source = |ticks: u64| -> Result<i64, Error> {
        samples(ticks)?
            .checked_add(audio.media_at_zero)
            .ok_or(Error::Overflow("timestamp"))
    };
    // The audio of a span ends with it, or earlier where the source's did.
    let sounding = |span: &VideoSpan| {
        span.duration
            .min(audio.presentation_end.saturating_sub(span.start))
    };

    let mut packets = durations.enumerate().peekable();
    // Media position of the next packet in the source.
    let mut position = 0i64;
    let mut placed: Option<Placed> = None;
    let mut runs: Vec<PacketRun> = Vec::new();
    let mut media = 0u64;
    // Where the span starts in the new file, and where its sound ends there.
    let mut start = 0u64;
    let mut presented = 0u64;
    for (k, span) in video.iter().enumerate() {
        let length = sounding(span);
        if length == 0 {
            break;
        }
        let target = in_source(span.start)?;
        let end = in_source(span.start + length)?;
        let zero = target - samples(start)?;
        // The position in the source that goes where the audio written so
        // far ends: the sound of this span's first frame, moved by as much
        // as that end misses the joint.
        let wanted = match placed {
            Some(p) => Some(target + (p.end - (p.zero + samples(start)?))),
            None => None,
        };
        while let Some(&(_, duration)) = packets.peek() {
            let duration = i64::from(duration);
            let before = match wanted {
                // The nearest boundary: skip while the next one is nearer.
                Some(wanted) => 2 * position + duration <= 2 * wanted,
                // The first packet kept is the one that contains `target`.
                None => position + duration <= target,
            };
            if !before {
                break;
            }
            position += duration;
            packets.next();
        }
        // Another span with sound follows this one.
        let joined = length == span.duration && video.get(k + 1).is_some_and(|v| sounding(v) > 0);
        let joint = samples(start + span.duration)?;
        // Where the sound of this span ends in the new file.
        let sound_end = samples(start)? + (end - target);
        while let Some(&(index, duration)) = packets.peek() {
            let keep = match placed {
                // Up to the packet boundary nearest to the joint.
                Some(p) if joined => 2 * p.end + i64::from(duration) < 2 * (p.zero + joint),
                // Every packet that starts before the sound ends.
                Some(p) => p.end < p.zero + sound_end,
                None => position < end,
            };
            if !keep {
                break;
            }
            let p = placed.get_or_insert(Placed {
                zero,
                first: position,
                end: position,
            });
            p.end += i64::from(duration);
            match runs.last_mut() {
                Some(run) if run.first + run.count == index => run.count += 1,
                _ => runs.push(PacketRun {
                    first: index,
                    count: 1,
                }),
            }
            media += u64::from(duration);
            position += i64::from(duration);
            packets.next();
        }
        presented = start + length;
        start += span.duration;
        if !joined {
            break;
        }
    }
    let Some(placed) = placed else {
        return Ok(None);
    };
    let edits = timing::audio_edits(
        placed.zero,
        placed.first,
        media,
        presented,
        audio.rate,
        timescale,
    )?;
    if edits.is_empty() {
        return Ok(None);
    }
    Ok(Some(AudioCut {
        runs,
        media_position: placed.first,
        target: placed.zero,
        edits,
    }))
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Steps of the progress value.
const PROGRESS_STEPS: u16 = 1000;
/// How much of the source is read at once.
const COPY_BUFFER: u64 = 1 << 20;

/// Calls the callback when the progress has moved by a step.
struct Progress<'a> {
    callback: &'a mut dyn FnMut(f32) -> Flow,
    total: u64,
    last: Option<u16>,
}

impl<'a> Progress<'a> {
    fn new(callback: &'a mut dyn FnMut(f32) -> Flow, total: u64) -> Self {
        Self {
            callback,
            total: total.max(1),
            last: None,
        }
    }

    fn report(&mut self, done: u64) -> Result<(), Error> {
        let steps = u128::from(done) * u128::from(PROGRESS_STEPS) / u128::from(self.total);
        let steps = u16::try_from(steps).map_or(PROGRESS_STEPS, |s| s.min(PROGRESS_STEPS));
        if self.last == Some(steps) {
            return Ok(());
        }
        self.last = Some(steps);
        match (self.callback)(f32::from(steps) / f32::from(PROGRESS_STEPS)) {
            Flow::Continue => Ok(()),
            Flow::Stop => Err(Error::Cancelled),
        }
    }
}

/// Writes and syncs the whole new file. The file is closed on return.
///
/// The last step of the progress (1.0) comes after the sync, so a slow flush
/// is not shown as done, and it can still be cancelled there.
fn write_part(
    src: &mut File,
    part: File,
    plan: &Plan,
    progress: &mut Progress<'_>,
) -> Result<(), Error> {
    let mut out = BufWriter::with_capacity(1 << 20, part);
    out.write_all(&plan.head)?;
    let mut buffer =
        vec![0u8; usize::try_from(COPY_BUFFER).map_err(|_| Error::Overflow("buffer"))?];
    let mut done = 0u64;
    for run in &plan.runs {
        src.seek(SeekFrom::Start(run.offset))?;
        let mut left = run.len;
        while left > 0 {
            let take =
                usize::try_from(left.min(COPY_BUFFER)).map_err(|_| Error::Overflow("run"))?;
            let chunk = buffer
                .get_mut(..take)
                .ok_or(Error::Internal("copy buffer too small"))?;
            src.read_exact(chunk).map_err(|e| match e.kind() {
                io::ErrorKind::UnexpectedEof => source::shrank(),
                _ => Error::Io(e),
            })?;
            out.write_all(chunk)?;
            left -= len64(take);
            done += len64(take);
            // 1.0 is kept for after the sync.
            if done < plan.payload {
                progress.report(done)?;
            }
        }
    }
    let file = out.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    file.sync_all()?;
    progress.report(plan.payload)
}
