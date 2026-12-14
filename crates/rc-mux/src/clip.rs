//! Clip writer: a conventional, fast-start MP4 (`ftyp`, `moov`, `mdat`) from
//! packets that are already in memory.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rc_core::{AudioTrackConfig, Packet, SyncPoint, Track, VideoTrackConfig};

use crate::aac::{self, AacRates};
use crate::av1::{self, SampleData};
use crate::boxes::{BoxBuf, len64, u32_field};
use crate::mp4::{self, Created, Edit, MoovKind, SampleEntry, TrackDesc, TrackIndex};
use crate::timing::{self, AudioWindow};
use crate::{Error, share_read_only, ticks_to_duration, video_sequence_header};

/// The audio half of a clip.
#[derive(Debug, Clone, Copy)]
pub struct ClipAudio<'a> {
    pub config: &'a AudioTrackConfig,
    pub packets: &'a [Packet],
}

/// What [`write_clip`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSummary {
    /// Duration of the video, which is the duration of the file.
    pub duration: Duration,
    pub video_frames: usize,
    /// Audio frames stored (including silent ones); 0 for a video-only file.
    pub audio_frames: usize,
    /// Size of the file in bytes.
    pub bytes: u64,
    /// How long the audio plays. Equal to `duration` when the audio given
    /// reaches the end of the video; shorter by what is missing otherwise.
    pub audio_duration: Duration,
    /// Silent frames stored where audio was missing (before a late start or
    /// in a hole); included in `audio_frames`.
    pub silent_audio_frames: usize,
    /// Video packets left out because they carried no frame (a temporal
    /// delimiter only).
    pub skipped_video: usize,
}

/// Interleaving granularity: one chunk per track per half second.
const CHUNKS_PER_SECOND: i64 = 2;

/// Waits between attempts to give a finished clip its final name. Another
/// program that opens the new file without allowing a rename (a virus
/// scanner, an indexer) usually lets go within a fraction of a second.
const RENAME_RETRY_MS: [u64; 8] = [10, 20, 50, 100, 200, 400, 600, 800];

/// The temporary name a clip is written under: `<path>.part`.
///
/// A `.part` file in the clip folder is either a clip being written right
/// now, the remains of a process that was killed while writing, or (rarely)
/// a complete clip whose rename failed, see [`Error::ClipNotRenamed`].
/// [`crate::sweep_partial_clips`] sorts out the last two at start-up.
#[must_use]
pub fn clip_part_path(path: &Path) -> PathBuf {
    let mut tmp = OsString::from(path.as_os_str());
    tmp.push(".part");
    PathBuf::from(tmp)
}

/// Writes `path` atomically: the file is written as `<path>.part`, synced and
/// renamed, so a crash never leaves a half-written clip under the final name.
///
/// If the rename fails because another program holds the new file open, it
/// is retried for about two seconds. If it still fails the complete clip is
/// kept under its `.part` name and [`Error::ClipNotRenamed`] says where.
///
/// # Errors
/// See [`write_clip`]; also I/O errors from creating or syncing (the partial
/// file is removed), and [`Error::ClipNotRenamed`].
pub fn write_clip_file(
    path: &Path,
    video: &VideoTrackConfig,
    video_packets: &[Packet],
    audio: Option<ClipAudio<'_>>,
) -> Result<ClipSummary, Error> {
    let tmp = clip_part_path(path);
    let written = (|| {
        let file = create_part(&tmp)?;
        let mut writer = BufWriter::with_capacity(1 << 20, file);
        let summary = write_clip(&mut writer, video, video_packets, audio)?;
        let file = writer.into_inner().map_err(|e| Error::Io(e.into_error()))?;
        file.sync_all()?;
        Ok(summary)
    })();
    let summary = match written {
        Ok(summary) => summary,
        Err(e) => {
            // Best effort: the error being returned matters more.
            if let Err(e) = fs::remove_file(&tmp)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %tmp.display(), error = %e, "clip: could not remove partial file");
            }
            return Err(e);
        }
    };
    match rename_with_retry(&tmp, path) {
        Ok(()) => Ok(summary),
        Err(source) => {
            tracing::error!(
                part = %tmp.display(),
                path = %path.display(),
                error = %source,
                "clip: written but could not be renamed; keeping the .part file"
            );
            Err(Error::ClipNotRenamed {
                part: tmp,
                path: path.to_path_buf(),
                source,
            })
        }
    }
}

/// Creates (or replaces) the temporary file. While it is being written
/// nothing else may write, rename or delete it; reading is allowed.
fn create_part(tmp: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    share_read_only(&mut options).open(tmp)
}

/// Renames, retrying while the failure looks like another program holding
/// the file (access denied, sharing or lock violation).
pub(crate) fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut waits = RENAME_RETRY_MS.iter();
    loop {
        let error = match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        // Windows: ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION,
        // ERROR_LOCK_VIOLATION.
        let held = error.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(error.raw_os_error(), Some(5 | 32 | 33));
        match waits.next() {
            Some(ms) if held => thread::sleep(Duration::from_millis(*ms)),
            _ => return Err(error),
        }
    }
}

/// Writes a fast-start MP4 of the given packets to `out`.
///
/// `video_packets` must start with a key frame and have increasing
/// timestamps. The first video frame is presented at time zero; audio is
/// aligned to it as described in the crate docs. Audio packets that are not
/// needed (ending before the first frame or starting after the end of the
/// video) are left out, and missing audio is replaced by silent frames.
///
/// # Errors
/// [`Error::NoVideo`], [`Error::FirstNotKeyFrame`], [`Error::NonMonotonic`],
/// [`Error::Av1`] / [`Error::Aac`] for invalid codec data, [`Error::Io`].
pub fn write_clip<W: Write>(
    mut out: W,
    video: &VideoTrackConfig,
    video_packets: &[Packet],
    audio: Option<ClipAudio<'_>>,
) -> Result<ClipSummary, Error> {
    let sequence_header = video_sequence_header(video)?;
    let first = video_packets.first().ok_or(Error::NoVideo)?;
    if !first.is_sync() {
        return Err(Error::FirstNotKeyFrame);
    }
    let v0 = first.pts;

    // Video samples. A packet without a frame in it is left out; the first
    // packet must be a real key frame.
    let mut v_kept: Vec<(&Packet, SampleData)> = Vec::with_capacity(video_packets.len());
    for (i, p) in video_packets.iter().enumerate() {
        match av1::convert_temporal_unit(&p.data)? {
            Some(data) => v_kept.push((p, data)),
            None if i == 0 => return Err(Error::Av1("temporal unit contains no frame data")),
            None => {}
        }
    }
    let skipped_video = video_packets.len() - v_kept.len();
    let mut v_samples = Vec::with_capacity(v_kept.len());
    for (i, (p, data)) in v_kept.iter().enumerate() {
        let duration = match v_kept.get(i + 1) {
            Some((next, _)) => positive_delta(next.pts - p.pts, Track::Video)?,
            None if p.duration > 0 => p.duration,
            None => video.frame_duration,
        };
        v_samples.push(Sample {
            size: u32_field(data.len(), "sample size")?,
            duration,
            sync: p.sync,
            chunk: chunk_index(p.pts - v0, video.timescale),
        });
    }
    let video_duration: u64 = v_samples.iter().map(|s| u64::from(s.duration)).sum();
    let video_end = v0 + i64::try_from(video_duration).map_err(|_| Error::Overflow("duration"))?;

    // Audio samples.
    let audio_track = match audio {
        Some(a) => select_audio(a, video, v0, video_end, video_duration)?,
        None => None,
    };

    // File layout: interleave the tracks in half-second chunks.
    let a_samples = audio_track.as_ref().map_or(&[][..], |a| &a.samples[..]);
    let plan = chunk_plan(&v_samples, a_samples);
    let payload: u64 = v_samples
        .iter()
        .chain(a_samples)
        .map(|s| u64::from(s.size))
        .sum();

    let video_spec = TrackSpec {
        track_id: mp4::VIDEO_TRACK_ID,
        timescale: video.timescale,
        entry: SampleEntry::Av1 {
            config: video,
            sequence_header: &sequence_header,
        },
        edits: vec![Edit {
            duration: video_duration,
            media_time: 0,
        }],
    };
    let audio_spec = match &audio_track {
        Some(a) => Some(TrackSpec {
            track_id: mp4::AUDIO_TRACK_ID,
            timescale: a.config.sample_rate,
            entry: SampleEntry::Aac {
                config: a.config,
                asc: aac::checked_asc(a.config)?,
                rates: AacRates::measured(
                    a.config,
                    &a.samples.iter().map(|s| s.size).collect::<Vec<_>>(),
                ),
            },
            edits: a.edits.clone(),
        }),
        None => None,
    };
    let head = fast_start_head(
        video.timescale,
        &video_spec,
        audio_spec.as_ref(),
        &plan,
        &v_samples,
        a_samples,
        Created::Now,
    )?;

    out.write_all(&head)?;
    for chunk in &plan {
        match chunk.track {
            Track::Video => {
                for i in chunk.first..chunk.first + chunk.count {
                    let (packet, data) = v_kept
                        .get(i)
                        .ok_or(Error::Internal("chunk plan out of range"))?;
                    out.write_all(data.bytes(&packet.data)?)?;
                }
            }
            Track::Audio => {
                let track = audio_track
                    .as_ref()
                    .ok_or(Error::Internal("chunk plan out of range"))?;
                for i in chunk.first..chunk.first + chunk.count {
                    let bytes = match track.data.get(i) {
                        Some(AudioData::Packet(p)) => &p.data[..],
                        Some(AudioData::Silence) => track.silent.as_deref().unwrap_or(&[]),
                        None => return Err(Error::Internal("chunk plan out of range")),
                    };
                    out.write_all(bytes)?;
                }
            }
        }
    }
    out.flush()?;

    Ok(ClipSummary {
        duration: ticks_to_duration(video_duration, video.timescale),
        video_frames: v_samples.len(),
        audio_frames: a_samples.len(),
        bytes: len64(head.len()) + payload,
        audio_duration: audio_track.as_ref().map_or(Duration::ZERO, |a| {
            ticks_to_duration(timing::presentation_duration(&a.edits), video.timescale)
        }),
        silent_audio_frames: audio_track.as_ref().map_or(0, |a| a.silent_frames),
        skipped_video,
    })
}

/// One sample of a fast-start file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    pub size: u32,
    pub duration: u32,
    pub sync: SyncPoint,
    /// Half-second chunk it belongs to, see [`chunk_index`].
    pub chunk: u64,
}

/// One track of a fast-start file, without its sample index.
#[derive(Debug)]
pub(crate) struct TrackSpec<'a> {
    pub track_id: u32,
    pub timescale: u32,
    pub entry: SampleEntry<'a>,
    pub edits: Vec<Edit>,
}

impl<'a> TrackSpec<'a> {
    fn describe<'b>(&self, index: &'b TrackIndex) -> TrackDesc<'b>
    where
        'a: 'b,
    {
        TrackDesc {
            track_id: self.track_id,
            timescale: self.timescale,
            entry: self.entry,
            edits: self.edits.clone(),
            index,
        }
    }
}

/// Everything a fast-start file has in front of its sample data: `ftyp`,
/// `moov` and the `mdat` header. The data must follow in the order of `plan`.
pub(crate) fn fast_start_head(
    movie_timescale: u32,
    video: &TrackSpec<'_>,
    audio: Option<&TrackSpec<'_>>,
    plan: &[PlanChunk],
    v_samples: &[Sample],
    a_samples: &[Sample],
    created: Created,
) -> Result<Vec<u8>, Error> {
    let payload: u64 = v_samples
        .iter()
        .chain(a_samples)
        .map(|s| u64::from(s.size))
        .sum();
    let mut ftyp = BoxBuf::new();
    let brands = match video.entry {
        SampleEntry::Avc { .. } => &mp4::AVC_BRANDS,
        _ => &mp4::CLIP_BRANDS,
    };
    mp4::write_ftyp(&mut ftyp, brands)?;
    let mut mdat_header = BoxBuf::new();
    let header_len = mdat_header.mdat_header(payload);

    // The moov size depends on whether 64-bit offsets are needed, which
    // depends on the moov size: iterate until stable (at most twice).
    let mut moov = BoxBuf::new();
    let mut moov_len = 0u64;
    for _ in 0..4 {
        let data_start = len64(ftyp.len()) + moov_len + header_len;
        let (v_index, a_index) = build_indexes(plan, v_samples, a_samples, data_start)?;
        let mut tracks = vec![video.describe(&v_index)];
        if let Some(a) = audio {
            tracks.push(a.describe(&a_index));
        }
        moov.clear();
        mp4::write_moov(
            &mut moov,
            movie_timescale,
            &tracks,
            MoovKind::Regular,
            created,
        )?;
        if len64(moov.len()) == moov_len {
            break;
        }
        moov_len = len64(moov.len());
    }
    if len64(moov.len()) != moov_len {
        return Err(Error::Internal("moov size did not converge"));
    }
    Ok([ftyp.as_slice(), moov.as_slice(), mdat_header.as_slice()].concat())
}

/// Where the bytes of one stored audio frame come from.
#[derive(Debug, Clone, Copy)]
enum AudioData<'a> {
    Packet(&'a Packet),
    Silence,
}

#[derive(Debug)]
struct AudioTrack<'a> {
    config: &'a AudioTrackConfig,
    data: Vec<AudioData<'a>>,
    samples: Vec<Sample>,
    edits: Vec<Edit>,
    /// The silent frame, if the track's layout has one.
    silent: Option<Arc<[u8]>>,
    silent_frames: usize,
}

fn positive_delta(delta: i64, track: Track) -> Result<u32, Error> {
    if delta <= 0 {
        return Err(Error::NonMonotonic(track));
    }
    u32::try_from(delta).map_err(|_| Error::Overflow("sample duration"))
}

/// Half-second chunk number of a time `ticks` after the first video frame.
pub(crate) fn chunk_index(ticks: i64, timescale: u32) -> u64 {
    let chunk = (i64::from(timescale) / CHUNKS_PER_SECOND).max(1);
    u64::try_from(ticks.max(0) / chunk).unwrap_or(0)
}

fn select_audio<'a>(
    audio: ClipAudio<'a>,
    video: &VideoTrackConfig,
    v0: i64,
    video_end: i64,
    video_duration: u64,
) -> Result<Option<AudioTrack<'a>>, Error> {
    let cfg = audio.config;
    aac::checked_asc(cfg)?;
    let frame = cfg.samples_per_frame;
    let window =
        AudioWindow::new(v0, video.timescale, cfg)?.with_end(video_end, video.timescale, cfg)?;
    let needed: Vec<&Packet> = audio
        .packets
        .iter()
        .filter(|p| window.needed_at_start(p, frame) && window.before_end(p))
        .collect();
    let Some(first) = needed.first() else {
        tracing::warn!("clip: no audio overlaps the video; writing video only");
        return Ok(None);
    };
    let silent = aac::silent_frame(cfg);
    let max_fill = timing::max_fill_frames(cfg);
    let mut track = AudioTrack {
        config: cfg,
        data: Vec::with_capacity(needed.len()),
        samples: Vec::with_capacity(needed.len()),
        edits: Vec::new(),
        silent,
        silent_frames: 0,
    };

    // Audio that starts after the first frame: silent frames reach back to
    // it on the first packet's grid.
    let mut lead = timing::lead_in_frames(window.target, first.pts, frame);
    if track.silent.is_none() || lead > max_fill {
        lead = 0;
    }
    let first_pts =
        first.pts - i64::try_from(lead).map_err(|_| Error::Overflow("fill"))? * i64::from(frame);
    // Decoded position of the next stored frame.
    let mut position = first_pts;
    track.push_silence(lead, &mut position, &window, video.timescale)?;

    let mut previous: Option<&Packet> = None;
    for p in &needed {
        if let Some(prev) = previous {
            if p.pts <= prev.pts {
                return Err(Error::NonMonotonic(Track::Audio));
            }
            let expected = prev.pts + i64::from(timing::packet_samples(prev, frame));
            let fill = timing::hole_frames(expected, p.pts, frame);
            if fill > 0 && track.silent.is_some() && fill <= max_fill {
                track.push_silence(fill, &mut position, &window, video.timescale)?;
            } else if fill > 0 {
                tracing::warn!(
                    pts = p.pts,
                    expected,
                    "clip: hole in the audio could not be filled; later audio plays early"
                );
            }
        }
        previous = Some(p);
        let duration = timing::packet_samples(p, frame);
        track.push(
            AudioData::Packet(p),
            p.data.len(),
            duration,
            &mut position,
            &window,
            video.timescale,
        )?;
    }
    if track.silent_frames > 0 {
        tracing::info!(
            frames = track.silent_frames,
            lead_in = lead,
            "clip: missing audio replaced by silence"
        );
    }
    let media: u64 = track.samples.iter().map(|s| u64::from(s.duration)).sum();
    track.edits = timing::audio_edits(
        window.target,
        first_pts,
        media,
        video_duration,
        cfg.sample_rate,
        video.timescale,
    )?;
    if track.edits.is_empty() {
        tracing::warn!("clip: no audio overlaps the video; writing video only");
        return Ok(None);
    }
    Ok(Some(track))
}

impl<'a> AudioTrack<'a> {
    /// Appends one stored frame at decoded position `position` and advances
    /// it.
    fn push(
        &mut self,
        data: AudioData<'a>,
        size: usize,
        duration: u32,
        position: &mut i64,
        window: &AudioWindow,
        video_timescale: u32,
    ) -> Result<(), Error> {
        // Chunk by the time the frame's sound plays relative to frame zero.
        let rel = rc_core::rescale(
            *position - window.target,
            self.config.sample_rate,
            video_timescale,
        )
        .ok_or(Error::Overflow("timestamp"))?;
        self.samples.push(Sample {
            size: u32_field(size, "sample size")?,
            duration,
            sync: SyncPoint::Yes,
            chunk: chunk_index(rel, video_timescale),
        });
        self.data.push(data);
        *position += i64::from(duration);
        Ok(())
    }

    fn push_silence(
        &mut self,
        frames: u64,
        position: &mut i64,
        window: &AudioWindow,
        video_timescale: u32,
    ) -> Result<(), Error> {
        let size = self.silent.as_ref().map_or(0, |s| s.len());
        let duration = self.config.samples_per_frame;
        for _ in 0..frames {
            self.push(
                AudioData::Silence,
                size,
                duration,
                position,
                window,
                video_timescale,
            )?;
            self.silent_frames += 1;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanChunk {
    pub track: Track,
    pub first: usize,
    pub count: usize,
}

/// Orders the chunks of both tracks by time: for each half second, the
/// video chunk then the audio chunk.
pub(crate) fn chunk_plan(video: &[Sample], audio: &[Sample]) -> Vec<PlanChunk> {
    let mut plan = Vec::new();
    let (mut vi, mut ai) = (0usize, 0usize);
    loop {
        let next_v = video.get(vi).map(|s| s.chunk);
        let next_a = audio.get(ai).map(|s| s.chunk);
        let k = match (next_v, next_a) {
            (Some(v), Some(a)) => v.min(a),
            (Some(v), None) => v,
            (None, Some(a)) => a,
            (None, None) => break,
        };
        for (track, samples, cursor) in [
            (Track::Video, video, &mut vi),
            (Track::Audio, audio, &mut ai),
        ] {
            let first = *cursor;
            while samples.get(*cursor).is_some_and(|s| s.chunk == k) {
                *cursor += 1;
            }
            if *cursor > first {
                plan.push(PlanChunk {
                    track,
                    first,
                    count: *cursor - first,
                });
            }
        }
    }
    plan
}

fn build_indexes(
    plan: &[PlanChunk],
    video: &[Sample],
    audio: &[Sample],
    data_start: u64,
) -> Result<(TrackIndex, TrackIndex), Error> {
    let mut v = TrackIndex::default();
    let mut a = TrackIndex::default();
    let mut offset = data_start;
    for chunk in plan {
        let (samples, index) = match chunk.track {
            Track::Video => (video, &mut v),
            Track::Audio => (audio, &mut a),
        };
        let chunk_samples = samples
            .get(chunk.first..chunk.first + chunk.count)
            .ok_or(Error::Internal("chunk plan out of range"))?;
        index.push_chunk(offset, u32_field(chunk.count, "chunk samples")?);
        for s in chunk_samples {
            index.push_sample(s.size, s.duration, s.sync)?;
            offset += u64::from(s.size);
        }
    }
    Ok((v, a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(chunk: u64) -> Sample {
        Sample {
            size: 1,
            duration: 1,
            sync: SyncPoint::Yes,
            chunk,
        }
    }

    #[test]
    fn plan_interleaves_by_time() {
        let v = [s(0), s(0), s(1), s(1), s(3)];
        let a = [s(0), s(1), s(2), s(2), s(4)];
        let plan: Vec<_> = chunk_plan(&v, &a)
            .iter()
            .map(|c| (c.track, c.first, c.count))
            .collect();
        assert_eq!(
            plan,
            vec![
                (Track::Video, 0, 2),
                (Track::Audio, 0, 1),
                (Track::Video, 2, 2),
                (Track::Audio, 1, 1),
                (Track::Audio, 2, 2),
                (Track::Video, 4, 1),
                (Track::Audio, 4, 1),
            ]
        );
    }
}
