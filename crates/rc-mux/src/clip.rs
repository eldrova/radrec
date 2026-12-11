//! Clip writer: a conventional, fast-start MP4 (`ftyp`, `moov`, `mdat`) from
//! packets that are already in memory.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_core::{AudioTrackConfig, Packet, SyncPoint, Track, VideoTrackConfig};

use crate::aac::{self, AacRates};
use crate::av1;
use crate::boxes::{BoxBuf, len64, u32_field};
use crate::mp4::{self, Edit, MoovKind, SampleEntry, TrackDesc, TrackIndex};
use crate::timing::{self, AudioWindow};
use crate::{Error, ticks_to_duration, video_sequence_header};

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
    /// Audio packets stored (including pre-roll); 0 for a video-only file.
    pub audio_frames: usize,
    /// Size of the file in bytes.
    pub bytes: u64,
}

/// Interleaving granularity: one chunk per track per half second.
const CHUNKS_PER_SECOND: i64 = 2;

/// Writes `path` atomically: the file is written as `<path>.part`, synced and
/// renamed, so a crash never leaves a half-written clip under the final name.
///
/// # Errors
/// See [`write_clip`]; also I/O errors from creating, syncing or renaming.
pub fn write_clip_file(
    path: &Path,
    video: &VideoTrackConfig,
    video_packets: &[Packet],
    audio: Option<ClipAudio<'_>>,
) -> Result<ClipSummary, Error> {
    let mut tmp = OsString::from(path.as_os_str());
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let file = File::create(&tmp)?;
        let mut writer = BufWriter::with_capacity(1 << 20, file);
        let summary = write_clip(&mut writer, video, video_packets, audio)?;
        let file = writer.into_inner().map_err(|e| Error::Io(e.into_error()))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(summary)
    })();
    if result.is_err() {
        // Best effort: the error being returned matters more.
        if let Err(e) = fs::remove_file(&tmp) {
            tracing::warn!(path = %tmp.display(), error = %e, "clip: could not remove partial file");
        }
    }
    result
}

/// Writes a fast-start MP4 of the given packets to `out`.
///
/// `video_packets` must start with a key frame and have increasing
/// timestamps. The first video frame is presented at time zero; audio is
/// aligned to it with an edit list (see the crate docs). Audio packets that
/// are not needed (before the decoder pre-roll packet or starting after the
/// end of the video) are left out.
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

    // Video samples.
    let mut v_data = Vec::with_capacity(video_packets.len());
    let mut v_samples = Vec::with_capacity(video_packets.len());
    for (i, p) in video_packets.iter().enumerate() {
        let duration = match video_packets.get(i + 1) {
            Some(next) => positive_delta(next.pts - p.pts, Track::Video)?,
            None if p.duration > 0 => p.duration,
            None => video.frame_duration,
        };
        let data = av1::convert_sample(&p.data)?;
        v_samples.push(Sample {
            size: u32_field(data.len(), "sample size")?,
            duration,
            sync: p.sync,
            chunk: chunk_index(p.pts - v0, video.timescale),
        });
        v_data.push(data);
    }
    let video_duration: u64 = v_samples.iter().map(|s| u64::from(s.duration)).sum();
    let video_end = v0 + i64::try_from(video_duration).map_err(|_| Error::Overflow("duration"))?;

    // Audio samples.
    let audio_track = match audio {
        Some(a) => select_audio(a, video, v0, video_end, video_duration)?,
        None => None,
    };

    // File layout: interleave the tracks in half-second chunks.
    let empty: [Sample; 0] = [];
    let a_samples = audio_track.as_ref().map_or(&empty[..], |a| &a.samples[..]);
    let plan = chunk_plan(&v_samples, a_samples);
    let payload: u64 = v_samples
        .iter()
        .chain(a_samples)
        .map(|s| u64::from(s.size))
        .sum();

    let mut ftyp = BoxBuf::new();
    mp4::write_ftyp(&mut ftyp, &[b"isom", b"iso2", b"av01", b"mp41"])?;
    let mut mdat_header = BoxBuf::new();
    let header_len = mdat_header.mdat_header(payload);

    let rates = audio_track.as_ref().map(|a| {
        AacRates::measured(
            a.config,
            &a.samples.iter().map(|s| s.size).collect::<Vec<_>>(),
        )
    });
    let asc = match &audio_track {
        Some(a) => Some(aac::checked_asc(a.config)?),
        None => None,
    };

    // The moov size depends on whether 64-bit offsets are needed, which
    // depends on the moov size: iterate until stable (at most twice).
    let mut moov = BoxBuf::new();
    let mut moov_len = 0u64;
    for _ in 0..4 {
        let data_start = len64(ftyp.len()) + moov_len + header_len;
        let (v_index, a_index) = build_indexes(&plan, &v_samples, a_samples, data_start)?;
        let mut tracks = vec![TrackDesc {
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
            index: &v_index,
        }];
        if let (Some(a), Some(asc), Some(rates)) = (&audio_track, asc, rates) {
            tracks.push(TrackDesc {
                track_id: mp4::AUDIO_TRACK_ID,
                timescale: a.config.sample_rate,
                entry: SampleEntry::Aac {
                    config: a.config,
                    asc,
                    rates,
                },
                edits: a.edits.clone(),
                index: &a_index,
            });
        }
        moov.clear();
        mp4::write_moov(&mut moov, video.timescale, &tracks, MoovKind::Regular)?;
        if len64(moov.len()) == moov_len {
            break;
        }
        moov_len = len64(moov.len());
    }
    if len64(moov.len()) != moov_len {
        return Err(Error::Internal("moov size did not converge"));
    }

    out.write_all(ftyp.as_slice())?;
    out.write_all(moov.as_slice())?;
    out.write_all(mdat_header.as_slice())?;
    for chunk in &plan {
        match chunk.track {
            Track::Video => {
                for i in chunk.first..chunk.first + chunk.count {
                    let (data, packet) = v_data
                        .get(i)
                        .zip(video_packets.get(i))
                        .ok_or(Error::Internal("chunk plan out of range"))?;
                    out.write_all(data.bytes(&packet.data)?)?;
                }
            }
            Track::Audio => {
                let packets = audio_track.as_ref().map_or(&[][..], |a| &a.packets[..]);
                for i in chunk.first..chunk.first + chunk.count {
                    let packet = packets
                        .get(i)
                        .ok_or(Error::Internal("chunk plan out of range"))?;
                    out.write_all(&packet.data)?;
                }
            }
        }
    }
    out.flush()?;

    Ok(ClipSummary {
        duration: ticks_to_duration(video_duration, video.timescale),
        video_frames: v_samples.len(),
        audio_frames: a_samples.len(),
        bytes: len64(ftyp.len()) + moov_len + header_len + payload,
    })
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    size: u32,
    duration: u32,
    sync: SyncPoint,
    chunk: u64,
}

#[derive(Debug)]
struct AudioTrack<'a> {
    config: &'a AudioTrackConfig,
    packets: Vec<&'a Packet>,
    samples: Vec<Sample>,
    edits: Vec<Edit>,
}

fn positive_delta(delta: i64, track: Track) -> Result<u32, Error> {
    if delta <= 0 {
        return Err(Error::NonMonotonic(track));
    }
    u32::try_from(delta).map_err(|_| Error::Overflow("sample duration"))
}

/// Half-second chunk number of a time `ticks` after the first video frame.
fn chunk_index(ticks: i64, timescale: u32) -> u64 {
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
    let window =
        AudioWindow::new(v0, video.timescale, cfg)?.with_end(video_end, video.timescale, cfg)?;
    let packets: Vec<&Packet> = audio
        .packets
        .iter()
        .filter(|p| window.needed_at_start(p) && window.before_end(p))
        .collect();
    let Some(first) = packets.first() else {
        tracing::warn!("clip: no audio overlaps the video; writing video only");
        return Ok(None);
    };
    let mut samples = Vec::with_capacity(packets.len());
    let mut previous: Option<&Packet> = None;
    for p in &packets {
        if let Some(prev) = previous {
            if p.pts <= prev.pts {
                return Err(Error::NonMonotonic(Track::Audio));
            }
            if p.pts != prev.end_pts() {
                tracing::warn!(
                    pts = p.pts,
                    expected = prev.end_pts(),
                    "clip: audio is not contiguous"
                );
            }
        }
        previous = Some(p);
        let duration = if p.duration > 0 {
            p.duration
        } else {
            cfg.samples_per_frame
        };
        // Chunk by the time the packet's sound plays relative to frame zero.
        let rel = rc_core::rescale(p.pts - window.target, cfg.sample_rate, video.timescale)
            .ok_or(Error::Overflow("timestamp"))?;
        samples.push(Sample {
            size: u32_field(p.data.len(), "sample size")?,
            duration,
            sync: SyncPoint::Yes,
            chunk: chunk_index(rel, video.timescale),
        });
    }
    let media: u64 = samples.iter().map(|s| u64::from(s.duration)).sum();
    let edits = timing::audio_edits(
        window.target,
        first.pts,
        media,
        video_duration,
        cfg.sample_rate,
        video.timescale,
    )?;
    if edits.is_empty() {
        tracing::warn!("clip: no audio overlaps the video; writing video only");
        return Ok(None);
    }
    Ok(Some(AudioTrack {
        config: cfg,
        packets,
        samples,
        edits,
    }))
}

#[derive(Debug, Clone, Copy)]
struct PlanChunk {
    track: Track,
    first: usize,
    count: usize,
}

/// Orders the chunks of both tracks by time: for each half second, the
/// video chunk then the audio chunk.
fn chunk_plan(video: &[Sample], audio: &[Sample]) -> Vec<PlanChunk> {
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
