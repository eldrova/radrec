//! The writer thread's state: fragment assembly, the final index and the
//! switch to the regular layout.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rc_core::{AudioTrackConfig, Packet, SyncPoint, Track, VideoTrackConfig};

use super::{RecordingState, RecordingSummary, SLOT_LEN, Shared};
use crate::aac::{self, AacRates};
use crate::av1::{self, SampleData, SequenceHeader};
use crate::boxes::{BoxBuf, len64, u32_field};
use crate::mp4::{self, Edit, FragSample, MoovKind, SampleEntry, TrackDesc, TrackIndex, Traf};
use crate::timing::{self, AudioWindow};
use crate::{Error, ticks_to_duration};
#[derive(Debug)]
pub(super) struct Recorder {
    pub(super) path: PathBuf,
    pub(super) out: File,
    /// Bytes of the fragment being assembled; written with one call so a
    /// process crash cannot leave a `moof` without its data.
    pub(super) frag: Vec<u8>,
    /// File position after `frag` is written.
    pub(super) pos: u64,
    pub(super) slot_pos: u64,
    pub(super) video: VideoTrackConfig,
    pub(super) sequence_header: SequenceHeader,
    pub(super) audio: Option<AudioTrackConfig>,
    pub(super) fragment_ticks: i64,

    /// `pts` of the first video frame (time zero).
    pub(super) v0: Option<i64>,
    pub(super) window: Option<AudioWindow>,
    /// Decoded audio position that is media time zero in the fragments.
    pub(super) audio_base: Option<i64>,
    pub(super) pending_video: VecDeque<(Packet, SampleData)>,
    pub(super) pending_audio: VecDeque<Packet>,
    /// Audio received before the first video key frame.
    pub(super) pre_audio: VecDeque<Packet>,
    pub(super) last_video_pts: Option<i64>,
    pub(super) last_audio: Option<(i64, i64)>,
    pub(super) first_audio_written: Option<i64>,

    pub(super) v_index: TrackIndex,
    pub(super) a_index: TrackIndex,
    pub(super) sequence: u32,
    pub(super) init_written: bool,
    pub(super) buf: BoxBuf,
    pub(super) frag_video: Vec<FragSample>,
    pub(super) frag_audio: Vec<FragSample>,
    pub(super) skipped_before_key: u64,
    pub(super) shared: Arc<Shared>,
}

/// Audio kept while waiting for the first video key frame (about 11 s).
const MAX_PRE_AUDIO: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FragmentKind {
    /// Keep the newest video frame back (its duration is not known yet).
    Running,
    /// Write everything.
    Last,
}

impl Recorder {
    pub(super) fn push(&mut self, packet: Packet) -> Result<(), Error> {
        match packet.track {
            Track::Video => self.push_video(packet),
            Track::Audio => {
                if self.audio.is_none() {
                    return Ok(());
                }
                if self.window.is_some() {
                    self.accept_audio(packet);
                } else {
                    if self.pre_audio.len() >= MAX_PRE_AUDIO {
                        self.pre_audio.pop_front();
                    }
                    self.pre_audio.push_back(packet);
                }
                Ok(())
            }
        }
    }

    fn push_video(&mut self, packet: Packet) -> Result<(), Error> {
        if self.v0.is_none() {
            if !packet.is_sync() {
                self.skipped_before_key += 1;
                if self.skipped_before_key == 1 {
                    tracing::warn!("recording: dropping video until the first key frame");
                }
                return Ok(());
            }
            self.start(packet.pts)?;
        }
        if self.last_video_pts.is_some_and(|last| packet.pts <= last) {
            tracing::warn!(
                pts = packet.pts,
                "recording: dropping video packet with non-increasing pts"
            );
            return Ok(());
        }
        let data = av1::convert_sample(&packet.data)?;
        self.last_video_pts = Some(packet.pts);
        self.pending_video.push_back((packet, data));
        let span = match (self.pending_video.front(), self.pending_video.back()) {
            (Some((first, _)), Some((last, _))) => last.pts - first.pts,
            _ => 0,
        };
        if span >= self.fragment_ticks {
            self.write_fragment(FragmentKind::Running)?;
        }
        Ok(())
    }

    fn start(&mut self, v0: i64) -> Result<(), Error> {
        self.v0 = Some(v0);
        if let Some(cfg) = &self.audio {
            self.window = Some(AudioWindow::new(v0, self.video.timescale, cfg)?);
            let early = std::mem::take(&mut self.pre_audio);
            for p in early {
                self.accept_audio(p);
            }
        }
        Ok(())
    }

    fn accept_audio(&mut self, packet: Packet) {
        let Some(window) = self.window else {
            return;
        };
        if !window.needed_at_start(&packet) {
            return;
        }
        if self.audio_base.is_some_and(|base| packet.pts < base) {
            return;
        }
        if let Some((last_pts, last_end)) = self.last_audio {
            if packet.pts <= last_pts {
                tracing::warn!(
                    pts = packet.pts,
                    "recording: dropping audio packet with non-increasing pts"
                );
                return;
            }
            if packet.pts != last_end {
                tracing::warn!(
                    pts = packet.pts,
                    expected = last_end,
                    "recording: audio is not contiguous"
                );
            }
        }
        self.last_audio = Some((packet.pts, packet.end_pts()));
        self.pending_audio.push_back(packet);
    }

    /// Appends to the pending write.
    fn write(&mut self, bytes: &[u8]) {
        self.frag.extend_from_slice(bytes);
        self.pos += len64(bytes.len());
    }

    /// Writes the pending bytes with one call and syncs them to disk.
    fn commit(&mut self) -> Result<(), Error> {
        self.out.write_all(&self.frag)?;
        self.frag.clear();
        self.out.sync_data()?;
        Ok(())
    }

    fn audio_duration(&self, p: &Packet) -> u32 {
        match (&self.audio, p.duration) {
            (_, d) if d > 0 => d,
            (Some(cfg), _) => cfg.samples_per_frame,
            (None, _) => 0,
        }
    }

    fn write_fragment(&mut self, kind: FragmentKind) -> Result<(), Error> {
        let v0 = self
            .v0
            .ok_or(Error::Internal("fragment before first frame"))?;
        let count = match kind {
            FragmentKind::Running => self.pending_video.len().saturating_sub(1),
            FragmentKind::Last => self.pending_video.len(),
        };
        if count == 0 {
            return Ok(());
        }

        // Video samples: duration from the next frame's pts.
        self.frag_video.clear();
        let mut video_bytes = 0u64;
        let mut end_pts = v0;
        for i in 0..count {
            let (p, data) = self
                .pending_video
                .get(i)
                .ok_or(Error::Internal("pending video index"))?;
            let duration = match self.pending_video.get(i + 1) {
                Some((next, _)) => u32::try_from(next.pts - p.pts)
                    .map_err(|_| Error::Overflow("sample duration"))?,
                None if p.duration > 0 => p.duration,
                None => self.video.frame_duration,
            };
            let size = u32_field(data.len(), "sample size")?;
            self.frag_video.push(FragSample {
                size,
                duration,
                flags: if p.is_sync() {
                    mp4::FLAGS_SYNC
                } else {
                    mp4::FLAGS_NON_SYNC
                },
            });
            video_bytes += u64::from(size);
            end_pts = p.pts + i64::from(duration);
        }
        let first_video_pts = self
            .pending_video
            .front()
            .map(|(p, _)| p.pts)
            .ok_or(Error::Internal("pending video empty"))?;

        if !self.init_written {
            self.write_init_moov()?;
            self.init_written = true;
        }

        // Audio up to the end of this fragment's video.
        let audio_end = match (&self.audio, self.window) {
            (Some(cfg), Some(window)) => {
                Some(window.with_end(end_pts, self.video.timescale, cfg)?)
            }
            _ => None,
        };
        let audio_count = match audio_end {
            Some(w) => self
                .pending_audio
                .iter()
                .take_while(|p| w.before_end(p))
                .count(),
            None => 0,
        };

        self.frag_audio.clear();
        let mut audio_bytes = 0u64;
        for i in 0..audio_count {
            let p = self
                .pending_audio
                .get(i)
                .ok_or(Error::Internal("pending audio index"))?;
            let size = u32_field(p.data.len(), "sample size")?;
            let duration = self.audio_duration(p);
            self.frag_audio.push(FragSample {
                size,
                duration,
                flags: mp4::FLAGS_SYNC,
            });
            audio_bytes += u64::from(size);
        }
        let audio_base_time = match (self.pending_audio.front(), self.audio_base) {
            (Some(p), Some(base)) if audio_count > 0 => {
                u64::try_from(p.pts - base).map_err(|_| Error::Internal("audio before base"))?
            }
            _ => 0,
        };
        if audio_count > 0 && self.first_audio_written.is_none() {
            self.first_audio_written = self.pending_audio.front().map(|p| p.pts);
        }

        // moof + mdat header.
        let mut trafs = Vec::with_capacity(2);
        trafs.push(Traf {
            track_id: mp4::VIDEO_TRACK_ID,
            base_decode_time: u64::try_from(first_video_pts - v0)
                .map_err(|_| Error::Internal("video before start"))?,
            samples: &self.frag_video,
            data_start: 0,
            per_sample_flags: true,
        });
        if audio_count > 0 {
            trafs.push(Traf {
                track_id: mp4::AUDIO_TRACK_ID,
                base_decode_time: audio_base_time,
                samples: &self.frag_audio,
                data_start: video_bytes,
                per_sample_flags: false,
            });
        }
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        mp4::write_moof_and_mdat_header(
            &mut buf,
            self.sequence,
            &trafs,
            video_bytes + audio_bytes,
        )?;
        drop(trafs);
        self.write(buf.as_slice());
        let video_offset = self.pos;
        let header_len = buf.len();
        self.buf = buf;

        // Payload, and the final index as we go.
        self.v_index
            .push_chunk(video_offset, u32_field(count, "chunk samples")?);
        for i in 0..count {
            let (sample, (packet, data)) = self
                .frag_video
                .get(i)
                .copied()
                .zip(self.pending_video.pop_front())
                .ok_or(Error::Internal("pending video index"))?;
            self.write(data.bytes(&packet.data)?);
            let sync = if sample.flags == mp4::FLAGS_SYNC {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            };
            self.v_index
                .push_sample(sample.size, sample.duration, sync)?;
        }
        self.a_index
            .push_chunk(self.pos, u32_field(audio_count, "chunk samples")?);
        for i in 0..audio_count {
            let (sample, packet) = self
                .frag_audio
                .get(i)
                .copied()
                .zip(self.pending_audio.pop_front())
                .ok_or(Error::Internal("pending audio index"))?;
            self.write(&packet.data);
            self.a_index
                .push_sample(sample.size, sample.duration, SyncPoint::Yes)?;
        }

        // Make the fragment durable before moving on.
        self.commit()?;
        self.sequence = self.sequence.wrapping_add(1);
        self.shared.written_bytes.store(self.pos, Ordering::Release);
        self.shared
            .written_ticks
            .store(self.v_index.total_duration, Ordering::Release);
        tracing::trace!(
            sequence = self.sequence,
            moof_and_header = header_len,
            video_bytes,
            audio_bytes,
            "recording: fragment written"
        );
        Ok(())
    }

    /// Writes the fragmented `moov`. Decides the audio media origin: the
    /// first queued audio packet, or the first frame's sound position if
    /// audio has not reached it yet (later fragments then start with a
    /// positive decode time).
    fn write_init_moov(&mut self) -> Result<(), Error> {
        let mut audio_edits = Vec::new();
        if let (Some(_), Some(window)) = (&self.audio, self.window) {
            let base = match self.pending_audio.front() {
                Some(p) if p.pts <= window.target => p.pts,
                _ => window.target,
            };
            self.audio_base = Some(base);
            // Drop anything earlier than the origin (only possible when no
            // audio had arrived yet).
            while self.pending_audio.front().is_some_and(|p| p.pts < base) {
                self.pending_audio.pop_front();
            }
            let media_time = window.target - base;
            if media_time > 0 {
                // Duration 0: "the rest of the presentation" in a movie
                // whose length is not known yet.
                audio_edits.push(Edit {
                    duration: 0,
                    media_time,
                });
            }
        }
        let empty = TrackIndex::default();
        let mut tracks = vec![TrackDesc {
            track_id: mp4::VIDEO_TRACK_ID,
            timescale: self.video.timescale,
            entry: SampleEntry::Av1 {
                config: &self.video,
                sequence_header: &self.sequence_header,
            },
            edits: Vec::new(),
            index: &empty,
        }];
        let asc;
        if let Some(cfg) = &self.audio {
            asc = aac::checked_asc(cfg)?;
            tracks.push(TrackDesc {
                track_id: mp4::AUDIO_TRACK_ID,
                timescale: cfg.sample_rate,
                entry: SampleEntry::Aac {
                    config: cfg,
                    asc,
                    rates: AacRates::nominal(cfg),
                },
                edits: audio_edits,
                index: &empty,
            });
        }
        let mut buf = BoxBuf::new();
        mp4::write_moov(
            &mut buf,
            self.video.timescale,
            &tracks,
            MoovKind::Fragmented,
        )?;
        drop(tracks);
        self.write(buf.as_slice());
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<RecordingSummary, Error> {
        let stopped_early = self.shared.state() == RecordingState::Overrun;
        if self.v0.is_none() {
            return Err(Error::NoVideo);
        }
        self.write_fragment(FragmentKind::Last)?;

        let video_duration = self.v_index.total_duration;
        let mut tracks = vec![TrackDesc {
            track_id: mp4::VIDEO_TRACK_ID,
            timescale: self.video.timescale,
            entry: SampleEntry::Av1 {
                config: &self.video,
                sequence_header: &self.sequence_header,
            },
            edits: vec![Edit {
                duration: video_duration,
                media_time: 0,
            }],
            index: &self.v_index,
        }];
        if let (Some(cfg), Some(window), Some(first)) =
            (&self.audio, self.window, self.first_audio_written)
        {
            let edits = timing::audio_edits(
                window.target,
                first,
                self.a_index.total_duration,
                video_duration,
                cfg.sample_rate,
                self.video.timescale,
            )?;
            if !edits.is_empty() {
                tracks.push(TrackDesc {
                    track_id: mp4::AUDIO_TRACK_ID,
                    timescale: cfg.sample_rate,
                    entry: SampleEntry::Aac {
                        config: cfg,
                        asc: aac::checked_asc(cfg)?,
                        rates: AacRates::measured(cfg, &self.a_index.sizes),
                    },
                    edits,
                    index: &self.a_index,
                });
            }
        }
        let mut moov = BoxBuf::new();
        mp4::write_moov(&mut moov, self.video.timescale, &tracks, MoovKind::Regular)?;
        drop(tracks);

        let moov_pos = self.pos;
        self.write(moov.as_slice());
        self.commit()?;

        // Switch to the regular layout with one 16-byte write.
        let mut slot = BoxBuf::new();
        slot.u32(1);
        slot.bytes(b"mdat");
        slot.u64(moov_pos - self.slot_pos);
        if slot.len() != SLOT_LEN {
            return Err(Error::Internal("slot size"));
        }
        self.out.seek(SeekFrom::Start(self.slot_pos))?;
        self.out.write_all(slot.as_slice())?;
        self.out.sync_data()?;

        Ok(RecordingSummary {
            path: self.path,
            duration: ticks_to_duration(video_duration, self.video.timescale),
            video_frames: len64(self.v_index.sample_count()),
            audio_frames: len64(self.a_index.sample_count()),
            bytes: self.pos,
            stopped_early,
        })
    }
}
