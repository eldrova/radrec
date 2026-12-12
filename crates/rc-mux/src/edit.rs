//! Lossless trimming of finished clips and recordings.
//!
//! [`read_index`] lists the frames of a file and [`trim_file`] writes a range
//! of them to a new file. Nothing is re-encoded: every kept video and audio
//! sample is copied byte for byte, with its duration, and both sample
//! descriptions are copied as they are. The result is a fast-start MP4
//! (`ftyp`, `moov`, `mdat`), laid out like a clip.
//!
//! The range starts on a key frame and ends on any frame. No edit list hides
//! video, so every player shows the same frames, including the ones that
//! ignore edit lists.
//!
//! Audio follows the rule of the writers (see the crate docs, "Timing"): the
//! track starts with the AAC packet that holds the sound of the first kept
//! frame, its edit list starts the presentation at exactly that sample, and it
//! ends with the video. The position of that sound is taken from the edit list
//! of the source, so a trimmed file is as well aligned as the source was.

mod source;

#[cfg(test)]
mod tests;

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_core::{SyncPoint, Track, rescale};

use self::source::{Source, SourceSample};
use crate::boxes::len64;
use crate::clip::{self, PlanChunk, Sample, TrackSpec};
use crate::mp4::{self, Edit, SampleEntry};
use crate::{Error, clip_part_path, ticks_to_duration, timing};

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
/// frame.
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

/// Writes the frames of `range`, with their audio, to `dst`. `src` is only
/// read.
///
/// The file is written as `<dst>.part`, synced and renamed, and the sample
/// data is streamed, so the source may be of any size. `progress` is called
/// with a value from 0.0 to 1.0; if it returns [`Flow::Stop`] the `.part` file
/// is removed and [`Error::Cancelled`] returned.
///
/// # Errors
/// * Everything [`read_index`] reports about `src`.
/// * [`Error::InvalidRange`]: `last` before `first`, past the last frame, or
///   `first` is not a key frame.
/// * [`Error::Exists`]: `dst` or its `.part` file is already there (so `dst`
///   can never be `src`). Nothing was overwritten.
/// * [`Error::Cancelled`], [`Error::Io`]: the `.part` file is removed.
/// * [`Error::ClipNotRenamed`]: the new file is complete under its `.part`
///   name but could not be renamed.
pub fn trim_file(
    src: &Path,
    dst: &Path,
    range: TrimRange,
    progress: &mut dyn FnMut(f32) -> Flow,
) -> Result<TrimSummary, Error> {
    let mut source = source::open(src)?;
    let plan = plan(&source, range)?;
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
        first = range.first,
        last = range.last,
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
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(part).map_err(|e| match e.kind() {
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

fn plan(source: &Source, range: TrimRange) -> Result<Plan, Error> {
    let video = &source.video;
    if range.last < range.first {
        return Err(Error::InvalidRange("the end is before the start"));
    }
    let frames = video
        .samples
        .get(range.first..=range.last)
        .ok_or(Error::InvalidRange("past the last frame"))?;
    if frames.first().map(|s| s.sync) != Some(SyncPoint::Yes) {
        return Err(Error::InvalidRange("the start is not a key frame"));
    }
    let timescale = video.timescale;
    let video_start: u64 = video
        .samples
        .iter()
        .take(range.first)
        .map(|s| u64::from(s.duration))
        .sum();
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

    let mut a_samples = Vec::new();
    let mut audio = None;
    if let Some(a) = &source.audio {
        let cut = cut_audio(
            a.track.samples.iter().map(|s| s.duration),
            AudioSource {
                media_at_zero: a.media_at_zero,
                presentation_end: a.presentation_end,
                rate: a.track.timescale,
            },
            VideoSpan {
                start: video_start,
                duration: video_duration,
                timescale,
            },
        )?;
        match cut {
            Some(cut) => {
                let kept = a
                    .track
                    .samples
                    .get(cut.first..cut.first + cut.count)
                    .ok_or(Error::Internal("audio cut out of range"))?;
                // Chunk by the time the sound plays relative to frame zero.
                let mut position = cut.media_position;
                for s in kept {
                    let rel = rescale(position - cut.target, a.track.timescale, timescale)
                        .ok_or(Error::Overflow("timestamp"))?;
                    a_samples.push(Sample {
                        size: s.size,
                        duration: s.duration,
                        sync: SyncPoint::Yes,
                        chunk: clip::chunk_index(rel, timescale),
                    });
                    position += i64::from(s.duration);
                }
                audio = Some((&a.track, kept, cut.edits));
            }
            None => tracing::warn!("trim: no audio overlaps the range; writing video only"),
        }
    }

    let chunks = clip::chunk_plan(&v_samples, &a_samples);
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
    let audio_spec = audio.as_ref().map(|(track, _, edits)| TrackSpec {
        track_id: mp4::AUDIO_TRACK_ID,
        timescale: track.timescale,
        entry: SampleEntry::Copied {
            track: Track::Audio,
            stsd: &track.stsd,
            tkhd_size: track.tkhd_size,
        },
        edits: edits.clone(),
    });
    let head = clip::fast_start_head(
        timescale,
        &video_spec,
        audio_spec.as_ref(),
        &chunks,
        &v_samples,
        &a_samples,
    )?;
    let kept_audio = audio.as_ref().map_or(&[][..], |(_, kept, _)| *kept);
    let runs = source_runs(&chunks, frames, kept_audio)?;
    Ok(Plan {
        head,
        payload: runs.iter().map(|r| r.len).sum(),
        runs,
        frames: frames.len(),
        video_duration,
    })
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

/// The kept part of the video.
#[derive(Debug, Clone, Copy)]
struct VideoSpan {
    /// Start in the source, in `timescale` units.
    start: u64,
    duration: u64,
    timescale: u32,
}

/// The kept part of the audio.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioCut {
    /// Index of the first kept packet and how many are kept.
    first: usize,
    count: usize,
    /// Media position of the first kept packet, in the source.
    media_position: i64,
    /// Media position, in the source, that plays with the first kept frame.
    target: i64,
    edits: Vec<Edit>,
}

/// Picks the packets (of the given `durations`) that sound during `video`, and
/// the edit list that aligns them. `None` if there are none.
fn cut_audio(
    durations: impl Iterator<Item = u32>,
    audio: AudioSource,
    video: VideoSpan,
) -> Result<Option<AudioCut>, Error> {
    let to_samples = |ticks: u64| -> Result<i64, Error> {
        i64::try_from(ticks)
            .ok()
            .and_then(|t| rescale(t, video.timescale, audio.rate))
            .and_then(|s| s.checked_add(audio.media_at_zero))
            .ok_or(Error::Overflow("timestamp"))
    };
    // The audio ends with the video, or earlier where the source's did.
    let length = video
        .duration
        .min(audio.presentation_end.saturating_sub(video.start));
    if length == 0 {
        return Ok(None);
    }
    let target = to_samples(video.start)?;
    let end = to_samples(video.start + length)?;

    let mut position = 0i64;
    let mut first = None;
    let mut count = 0usize;
    let mut media = 0u64;
    for (i, duration) in durations.enumerate() {
        if position >= end {
            break;
        }
        let next = position + i64::from(duration);
        // The first packet kept is the one that contains `target`.
        if first.is_some() || next > target {
            first.get_or_insert((i, position));
            count += 1;
            media += u64::from(duration);
        }
        position = next;
    }
    let Some((first, media_position)) = first else {
        return Ok(None);
    };
    let edits = timing::audio_edits(
        target,
        media_position,
        media,
        length,
        audio.rate,
        video.timescale,
    )?;
    if edits.is_empty() {
        return Ok(None);
    }
    Ok(Some(AudioCut {
        first,
        count,
        media_position,
        target,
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
