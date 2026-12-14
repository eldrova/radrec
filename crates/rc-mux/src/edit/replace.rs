//! Replacing the video of a finished clip or recording with a new encode of
//! the same frames.
//!
//! The new video arrives one temporal unit per source frame, in order, while
//! it is being encoded; its size is not known before the end. So the samples
//! go to a temporary file next to the destination first
//! (`<dst>.video.tmp`), and [`VideoReplacement::finish`] then writes the
//! fast-start file: a new `av01` sample entry, the new samples with the
//! durations of the source frames, and the audio track of the source copied
//! byte for byte with its edit list, exactly as a trim of the whole file
//! would copy it.
//!
//! The new video may also be H.264, and then of another size than the
//! source's (a copy for a service that takes no AV1): the frames are pushed
//! with [`VideoReplacement::push_h264`] and the file is written by
//! [`VideoReplacement::finish_h264`] with an `avc1` sample entry. Such a
//! file is an end product: this crate does not read it back.

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_core::{ColorInfo, SyncPoint, Track, VideoTrackConfig};

use super::source::{self, Source, SourceSample};
use super::{COPY_BUFFER, Flow, Progress, VideoSpan, create_part, keep_audio, refuse_existing};
use crate::boxes::{len64, u32_field};
use crate::clip::{self, PlanChunk, Sample, TrackSpec};
use crate::mp4::{self, Created, Edit, SampleEntry};
use crate::{Error, av1, clip_part_path, h264, ticks_to_duration, video_sequence_header};

/// What [`VideoReplacement::finish`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplaceSummary {
    /// Video samples stored. Fewer than the source's frames if the encoder
    /// left some out (the frame before lasts longer).
    pub frames: usize,
    pub duration: Duration,
    /// Size of the new file.
    pub bytes: u64,
    /// Size of the source file.
    pub source_bytes: u64,
}

/// The temporary file of the new video samples; removed when dropped.
#[derive(Debug)]
struct TempFile {
    path: PathBuf,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), error = %e, "could not remove the temporary video file");
        }
    }
}

/// The picture of an H.264 replacement, for
/// [`VideoReplacement::finish_h264`]. It may differ in size from the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264Video {
    pub width: u32,
    pub height: u32,
    /// Written into the `colr` box; the stream's VUI should say the same.
    pub color: ColorInfo,
}

/// The sample entry of the new video.
enum NewVideo<'a> {
    Av1 {
        config: &'a VideoTrackConfig,
        header: av1::SequenceHeader,
    },
    H264 {
        video: H264Video,
        avcc: Vec<u8>,
    },
}

impl NewVideo<'_> {
    fn entry(&self) -> SampleEntry<'_> {
        match self {
            Self::Av1 { config, header } => SampleEntry::Av1 {
                config,
                sequence_header: header,
            },
            Self::H264 { video, avcc } => SampleEntry::Avc {
                width: video.width,
                height: video.height,
                color: video.color,
                avcc,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NewSample {
    size: u32,
    duration: u32,
    sync: SyncPoint,
}

/// A new encode of a file's video, being collected. See the module docs.
///
/// Dropping it without [`finish`](Self::finish) removes the temporary file
/// and leaves nothing behind.
#[derive(Debug)]
pub struct VideoReplacement {
    source: Source,
    dst: PathBuf,
    // Closed before `guard` removes the file (fields drop in this order).
    temp: BufWriter<File>,
    guard: TempFile,
    samples: Vec<NewSample>,
    /// Source frames accounted for so far.
    taken: usize,
    /// SPS and PPS of the first H.264 key frame pushed; `None` for AV1.
    parameter_sets: Option<h264::ParameterSets>,
    /// The H.264 sample being built, reused from frame to frame.
    scratch: Vec<u8>,
}

fn temp_path(dst: &Path) -> PathBuf {
    let mut name = dst.as_os_str().to_owned();
    name.push(".video.tmp");
    PathBuf::from(name)
}

impl VideoReplacement {
    /// Opens `src` (only ever read) and prepares to write `dst`.
    ///
    /// # Errors
    /// * Everything [`read_index`](super::read_index) reports about `src`.
    /// * [`Error::Exists`]: `dst` or its `.part` file is already there.
    /// * [`Error::Io`]: the temporary file could not be created.
    pub fn start(src: &Path, dst: &Path) -> Result<Self, Error> {
        let source = source::open(src)?;
        if source.video.samples.is_empty() {
            return Err(Error::NoVideo);
        }
        refuse_existing(dst)?;
        refuse_existing(&clip_part_path(dst))?;
        let path = temp_path(dst);
        // A leftover of a killed run carries this name and nothing else does.
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        Ok(Self {
            source,
            dst: dst.to_path_buf(),
            temp: BufWriter::with_capacity(1 << 20, file),
            guard: TempFile { path },
            samples: Vec::new(),
            taken: 0,
            parameter_sets: None,
            scratch: Vec::new(),
        })
    }

    /// Frames of the source: [`push`](Self::push) must be called this often.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.source.video.samples.len()
    }

    /// Frames pushed so far.
    #[must_use]
    pub fn pushed(&self) -> usize {
        self.taken
    }

    /// Adds the encode of the next source frame: one AV1 temporal unit.
    ///
    /// A unit without a frame in it (a temporal delimiter only) stores
    /// nothing; the frame before it lasts longer instead.
    ///
    /// # Errors
    /// [`Error::FirstNotKeyFrame`], [`Error::FrameCount`] for more units than
    /// the source has frames, [`Error::Av1`] for a broken unit, [`Error::Io`].
    pub fn push(&mut self, unit: &[u8], sync: SyncPoint) -> Result<(), Error> {
        let expected = self.source.video.samples.len();
        let frame = self
            .source
            .video
            .samples
            .get(self.taken)
            .ok_or(Error::FrameCount {
                expected,
                got: self.taken + 1,
            })?;
        match av1::convert_temporal_unit(unit)? {
            Some(data) => {
                if self.samples.is_empty() && sync != SyncPoint::Yes {
                    return Err(Error::FirstNotKeyFrame);
                }
                let bytes = data.bytes(unit)?;
                self.temp.write_all(bytes)?;
                self.samples.push(NewSample {
                    size: u32_field(bytes.len(), "sample size")?,
                    duration: frame.duration,
                    sync,
                });
            }
            None => {
                let last = self
                    .samples
                    .last_mut()
                    .ok_or(Error::Av1("temporal unit contains no frame data"))?;
                last.duration = last
                    .duration
                    .checked_add(frame.duration)
                    .ok_or(Error::Overflow("sample duration"))?;
            }
        }
        self.taken += 1;
        Ok(())
    }

    /// Adds the H.264 encode of the next source frame: one access unit in
    /// Annex B format. The first one must be a key frame that carries its SPS
    /// and PPS; they describe the whole stream.
    ///
    /// # Errors
    /// [`Error::FirstNotKeyFrame`], [`Error::FrameCount`] for more units than
    /// the source has frames, [`Error::H264`] for a unit without a picture,
    /// a first unit without parameter sets or parameter sets that change,
    /// [`Error::Io`].
    pub fn push_h264(&mut self, access_unit: &[u8], sync: SyncPoint) -> Result<(), Error> {
        let expected = self.source.video.samples.len();
        let frame = self
            .source
            .video
            .samples
            .get(self.taken)
            .ok_or(Error::FrameCount {
                expected,
                got: self.taken + 1,
            })?;
        if self.samples.is_empty() && sync != SyncPoint::Yes {
            return Err(Error::FirstNotKeyFrame);
        }
        self.scratch.clear();
        let found =
            h264::append_sample(access_unit, self.parameter_sets.as_ref(), &mut self.scratch)?;
        if self.parameter_sets.is_none() {
            self.parameter_sets =
                Some(found.ok_or(Error::H264("the first key frame carries no parameter sets"))?);
        }
        self.temp.write_all(&self.scratch)?;
        self.samples.push(NewSample {
            size: u32_field(self.scratch.len(), "sample size")?,
            duration: frame.duration,
            sync,
        });
        self.taken += 1;
        Ok(())
    }

    /// Accounts for a source frame that has no new picture: the frame before
    /// it lasts longer instead.
    ///
    /// # Errors
    /// [`Error::FirstNotKeyFrame`] before the first picture,
    /// [`Error::FrameCount`] past the source's last frame.
    pub fn skip(&mut self) -> Result<(), Error> {
        let expected = self.source.video.samples.len();
        let frame = self
            .source
            .video
            .samples
            .get(self.taken)
            .ok_or(Error::FrameCount {
                expected,
                got: self.taken + 1,
            })?;
        let last = self.samples.last_mut().ok_or(Error::FirstNotKeyFrame)?;
        last.duration = last
            .duration
            .checked_add(frame.duration)
            .ok_or(Error::Overflow("sample duration"))?;
        self.taken += 1;
        Ok(())
    }

    /// Writes the new file: `video` describes the pushed stream.
    ///
    /// The file is written as `<dst>.part`, synced and renamed, like a trim.
    /// `progress` is called with a value from 0.0 to 1.0; if it returns
    /// [`Flow::Stop`] the `.part` file is removed and [`Error::Cancelled`]
    /// returned. The temporary file is removed in every case.
    ///
    /// # Errors
    /// * [`Error::FrameCount`]: fewer units were pushed than the source has
    ///   frames.
    /// * [`Error::InvalidConfig`]: `video` has another size or timescale than
    ///   the source.
    /// * [`Error::Exists`], [`Error::Cancelled`], [`Error::Io`],
    ///   [`Error::ClipNotRenamed`]: as for [`trim_file`](super::trim_file).
    pub fn finish(
        self,
        video: &VideoTrackConfig,
        progress: &mut dyn FnMut(f32) -> Flow,
    ) -> Result<ReplaceSummary, Error> {
        if self.parameter_sets.is_some() {
            return Err(Error::InvalidConfig("the pushed video is H.264, not AV1"));
        }
        let header = video_sequence_header(video)?;
        if video.timescale != self.source.video.timescale {
            return Err(Error::InvalidConfig(
                "the new video has another timescale than the source",
            ));
        }
        if (video.width, video.height) != (self.source.width, self.source.height) {
            return Err(Error::InvalidConfig(
                "the new video has another size than the source",
            ));
        }
        self.write(
            &NewVideo::Av1 {
                config: video,
                header,
            },
            progress,
        )
    }

    /// Writes the new file for frames pushed with
    /// [`push_h264`](Self::push_h264). Everything else is as for
    /// [`finish`](Self::finish), except that `video` may have another size
    /// than the source.
    ///
    /// # Errors
    /// As for [`finish`](Self::finish); [`Error::InvalidConfig`] if no H.264
    /// frame was pushed or the size does not fit an MP4 sample entry.
    pub fn finish_h264(
        self,
        video: &H264Video,
        progress: &mut dyn FnMut(f32) -> Flow,
    ) -> Result<ReplaceSummary, Error> {
        let Some(sets) = &self.parameter_sets else {
            return Err(Error::InvalidConfig("no H.264 frame was pushed"));
        };
        if video.width == 0 || video.height == 0 || video.width > 0xFFFF || video.height > 0xFFFF {
            return Err(Error::InvalidConfig("video dimensions out of range"));
        }
        let avcc = sets.avcc_record()?;
        self.write(
            &NewVideo::H264 {
                video: *video,
                avcc,
            },
            progress,
        )
    }

    /// Writes the fast-start file from the pushed samples.
    fn write(
        self,
        new: &NewVideo<'_>,
        progress: &mut dyn FnMut(f32) -> Flow,
    ) -> Result<ReplaceSummary, Error> {
        let Self {
            source,
            dst,
            temp,
            guard,
            samples,
            taken,
            ..
        } = self;
        let expected = source.video.samples.len();
        if taken != expected {
            return Err(Error::FrameCount {
                expected,
                got: taken,
            });
        }
        let timescale = source.video.timescale;
        let temp = temp.into_inner().map_err(|e| Error::Io(e.into_error()))?;
        drop(temp);
        // A handle of its own for the copy: the plan below borrows `source`.
        let mut src = source.file.try_clone()?;

        let mut time = 0i64;
        let mut v_samples = Vec::with_capacity(samples.len());
        for s in &samples {
            v_samples.push(Sample {
                size: s.size,
                duration: s.duration,
                sync: s.sync,
                chunk: clip::chunk_index(time, timescale),
            });
            time += i64::from(s.duration);
        }
        let video_duration = u64::try_from(time).map_err(|_| Error::Overflow("duration"))?;
        let audio = keep_audio(
            &source,
            &[VideoSpan {
                start: 0,
                duration: video_duration,
                timescale,
            }],
        )?;
        let a_samples = audio.as_ref().map_or(&[][..], |a| &a.samples[..]);
        let chunks = clip::chunk_plan(&v_samples, a_samples);
        let video_spec = TrackSpec {
            track_id: mp4::VIDEO_TRACK_ID,
            timescale,
            entry: new.entry(),
            edits: vec![Edit {
                duration: video_duration,
                media_time: 0,
            }],
        };
        let audio_spec = audio.as_ref().map(super::KeptAudio::spec);
        let head = clip::fast_start_head(
            timescale,
            &video_spec,
            audio_spec.as_ref(),
            &chunks,
            &v_samples,
            a_samples,
            Created::At(source.created),
        )?;
        let payload: u64 = v_samples
            .iter()
            .chain(a_samples)
            .map(|s| u64::from(s.size))
            .sum();
        let kept_audio = audio.as_ref().map_or(&[][..], |a| &a.kept[..]);
        let layout = Layout {
            head: &head,
            chunks: &chunks,
            video: &v_samples,
            audio: kept_audio,
            payload,
        };

        refuse_existing(&dst)?;
        let part = clip_part_path(&dst);
        let mut progress = Progress::new(progress, payload);
        progress.report(0)?;
        let file = create_part(&part)?;
        // From here on the `.part` file is ours to remove.
        let written = File::open(&guard.path)
            .map_err(Error::Io)
            .and_then(|video_data| write_part(&mut src, video_data, file, &layout, &mut progress))
            .and_then(|()| refuse_existing(&dst));
        if let Err(e) = written {
            // Best effort: the error being returned matters more.
            if let Err(e) = fs::remove_file(&part) {
                tracing::warn!(path = %part.display(), error = %e, "replace: could not remove partial file");
            }
            return Err(e);
        }
        if let Err(error) = clip::rename_with_retry(&part, &dst) {
            tracing::error!(
                part = %part.display(),
                path = %dst.display(),
                %error,
                "replace: written but could not be renamed; keeping the .part file"
            );
            return Err(Error::ClipNotRenamed {
                part,
                path: dst,
                source: error,
            });
        }
        let summary = ReplaceSummary {
            frames: v_samples.len(),
            duration: ticks_to_duration(video_duration, timescale),
            bytes: len64(head.len()) + payload,
            source_bytes: source.file_size,
        };
        tracing::info!(
            path = %dst.display(),
            frames = summary.frames,
            bytes = summary.bytes,
            source_bytes = summary.source_bytes,
            "video replaced"
        );
        Ok(summary)
    }
}

/// The new file, decided before anything is written.
#[derive(Debug)]
struct Layout<'a> {
    head: &'a [u8],
    chunks: &'a [PlanChunk],
    video: &'a [Sample],
    /// The kept audio packets, in the source.
    audio: &'a [SourceSample],
    payload: u64,
}

/// Copies `len` bytes from `from` to `out`, reporting progress.
fn copy(
    from: &mut impl Read,
    out: &mut impl Write,
    mut len: u64,
    buffer: &mut [u8],
    done: &mut u64,
    total: u64,
    progress: &mut Progress<'_>,
) -> Result<(), Error> {
    while len > 0 {
        let take = usize::try_from(len.min(len64(buffer.len())))
            .map_err(|_| Error::Overflow("copy length"))?;
        let chunk = buffer
            .get_mut(..take)
            .ok_or(Error::Internal("copy buffer too small"))?;
        from.read_exact(chunk).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => source::shrank(),
            _ => Error::Io(e),
        })?;
        out.write_all(chunk)?;
        len -= len64(take);
        *done += len64(take);
        // 1.0 is kept for after the sync.
        if *done < total {
            progress.report(*done)?;
        }
    }
    Ok(())
}

/// Writes and syncs the whole new file. The video samples are read from
/// `video_data` in order, the audio from its places in `src`.
fn write_part(
    src: &mut File,
    video_data: File,
    part: File,
    layout: &Layout<'_>,
    progress: &mut Progress<'_>,
) -> Result<(), Error> {
    let mut video_data = BufReader::with_capacity(1 << 20, video_data);
    let mut out = BufWriter::with_capacity(1 << 20, part);
    out.write_all(layout.head)?;
    let mut buffer =
        vec![0u8; usize::try_from(COPY_BUFFER).map_err(|_| Error::Overflow("buffer"))?];
    let mut done = 0u64;
    let out_of_range = || Error::Internal("chunk plan out of range");
    for chunk in layout.chunks {
        let range = chunk.first..chunk.first + chunk.count;
        match chunk.track {
            Track::Video => {
                let samples = layout.video.get(range).ok_or_else(out_of_range)?;
                let len = samples.iter().map(|s| u64::from(s.size)).sum();
                copy(
                    &mut video_data,
                    &mut out,
                    len,
                    &mut buffer,
                    &mut done,
                    layout.payload,
                    progress,
                )?;
            }
            Track::Audio => {
                let samples = layout.audio.get(range).ok_or_else(out_of_range)?;
                let mut position = None;
                for s in samples {
                    if position != Some(s.offset) {
                        src.seek(SeekFrom::Start(s.offset))?;
                    }
                    copy(
                        src,
                        &mut out,
                        u64::from(s.size),
                        &mut buffer,
                        &mut done,
                        layout.payload,
                        progress,
                    )?;
                    position = Some(s.offset + u64::from(s.size));
                }
            }
        }
    }
    let file = out.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    file.sync_all()?;
    progress.report(layout.payload)
}
