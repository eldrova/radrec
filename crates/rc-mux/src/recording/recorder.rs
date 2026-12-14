//! The writer thread's state: fragment assembly, the final index and the
//! switch to the regular layout.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rc_core::{AudioTrackConfig, Packet, SyncPoint, Track, VideoTrackConfig};

use super::finalize::{self, FinalAudio};
use super::marks::{MAX_MARKS, Mark, is_disk_full, room_for};
use super::{LogLimiter, RecordingEnd, RecordingState, RecordingSummary, Shared};
use crate::aac::{self, AacRates};
use crate::av1::{self, SampleData, SequenceHeader};
use crate::boxes::{BoxBuf, len64, u32_field};
use crate::mp4::{
    self, Created, Edit, FragSample, MoovKind, SampleEntry, TrackDesc, TrackIndex, Traf,
};
use crate::timing::{self, AudioWindow};
use crate::{Error, ticks_to_duration};

#[derive(Debug)]
pub(super) struct Recorder {
    pub(super) path: PathBuf,
    pub(super) out: File,
    /// Bytes of the fragment being assembled; written with one call so a
    /// process crash cannot leave a `moof` without its data.
    pub(super) frag: Vec<u8>,
    /// File position where the next byte goes: the end of the last fragment
    /// on disk plus whatever is in `frag`.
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
    /// Media time (from `audio_base`) of the next audio frame to be written.
    /// Counted from the durations written, so the fragments never show a
    /// jump in decode time even where a hole was filled to the nearest frame.
    pub(super) audio_time: u64,
    pub(super) pending_video: VecDeque<(Packet, SampleData)>,
    /// Audio accepted and not yet written, silent fill frames included.
    pub(super) pending_audio: VecDeque<Packet>,
    /// Audio received before the first video key frame.
    pub(super) pre_audio: VecDeque<Packet>,
    pub(super) last_video_pts: Option<i64>,
    /// `(pts, end)` of the newest real audio packet accepted.
    pub(super) last_audio: Option<(i64, i64)>,
    /// Decoded position of the first audio frame written.
    pub(super) first_audio_pts: Option<i64>,

    pub(super) v_index: TrackIndex,
    pub(super) a_index: TrackIndex,
    pub(super) sequence: u32,
    pub(super) init_written: bool,
    pub(super) buf: BoxBuf,
    pub(super) frag_video: Vec<FragSample>,
    pub(super) frag_audio: Vec<FragSample>,
    /// Where the newest fragments start, newest last: what to go back to if
    /// the final index does not fit on the disk.
    pub(super) marks: VecDeque<Mark>,

    /// Video is dropped until the next key frame (after a damaged packet).
    pub(super) waiting_for_key: bool,
    /// The silent frame for this track's layout, if there is one.
    pub(super) silent: Option<Arc<[u8]>>,
    pub(super) silent_frames: u64,
    pub(super) dropped_video: u64,
    pub(super) dropped_audio: u64,
    /// The error that stopped the writing; nothing is written after it
    /// except the final index.
    pub(super) write_error: Option<String>,
    pub(super) log: LogLimiter,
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

/// Removes a recording file that holds no media. Best effort.
pub(super) fn remove_empty(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "recording: could not remove the empty file");
    }
}

impl Recorder {
    /// Takes one packet from the queue. Never fails: what cannot be used is
    /// dropped and counted, and a write error stops the writing until
    /// [`Self::finish`].
    pub(super) fn push(&mut self, packet: Packet) {
        if self.write_error.is_some() {
            match packet.track {
                Track::Video => self.dropped_video += 1,
                Track::Audio => self.dropped_audio += 1,
            }
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        match packet.track {
            Track::Video => self.push_video(packet),
            Track::Audio => {
                if self.audio.is_none() {
                    return;
                }
                if self.window.is_some() {
                    self.accept_audio(packet);
                } else {
                    if self.pre_audio.len() >= MAX_PRE_AUDIO {
                        self.pre_audio.pop_front();
                    }
                    self.pre_audio.push_back(packet);
                }
            }
        }
    }

    fn drop_video(&mut self, pts: i64, why: &'static str) {
        self.dropped_video += 1;
        self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        if let Some(skipped) = self.log.pass() {
            tracing::warn!(pts, skipped, "recording: dropping video packet: {why}");
        }
    }

    fn drop_audio(&mut self, pts: i64, why: &'static str) {
        self.dropped_audio += 1;
        self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        if let Some(skipped) = self.log.pass() {
            tracing::warn!(pts, skipped, "recording: dropping audio packet: {why}");
        }
    }

    /// Video is dropped from here to the next key frame.
    fn wait_for_key(&mut self) {
        self.waiting_for_key = true;
        self.shared.waiting_for_key.store(true, Ordering::Relaxed);
    }

    /// A key frame was accepted: video flows again.
    fn key_arrived(&mut self) {
        self.waiting_for_key = false;
        self.shared.waiting_for_key.store(false, Ordering::Relaxed);
    }

    fn push_video(&mut self, packet: Packet) {
        if (self.v0.is_none() || self.waiting_for_key) && !packet.is_sync() {
            self.drop_video(packet.pts, "waiting for a key frame");
            return;
        }
        if self.last_video_pts.is_some_and(|last| packet.pts <= last) {
            self.drop_video(packet.pts, "its timestamp does not increase");
            return;
        }
        let data = match av1::convert_temporal_unit(&packet.data) {
            Ok(Some(data)) => data,
            Ok(None) => {
                // Nothing in it: no frame is lost, nothing refers to it.
                self.drop_video(packet.pts, "it contains no frame");
                return;
            }
            Err(e) => {
                // A frame is lost; what follows may refer to it.
                tracing::warn!(pts = packet.pts, error = %e, "recording: damaged video packet");
                self.drop_video(packet.pts, "it is damaged; resuming at the next key frame");
                self.wait_for_key();
                return;
            }
        };
        if self.v0.is_none()
            && let Err(e) = self.start(packet.pts)
        {
            tracing::warn!(pts = packet.pts, error = %e, "recording: cannot start at this frame");
            self.v0 = None;
            self.window = None;
            self.drop_video(packet.pts, "its timestamp is out of range");
            return;
        }
        self.key_arrived();
        self.last_video_pts = Some(packet.pts);
        self.pending_video.push_back((packet, data));
        let span = match (self.pending_video.front(), self.pending_video.back()) {
            (Some((first, _)), Some((last, _))) => last.pts - first.pts,
            _ => 0,
        };
        if span >= self.fragment_ticks {
            self.flush_fragment(FragmentKind::Running);
        }
    }

    fn start(&mut self, v0: i64) -> Result<(), Error> {
        if let Some(cfg) = &self.audio {
            self.window = Some(AudioWindow::new(v0, self.video.timescale, cfg)?);
        }
        self.v0 = Some(v0);
        let early = std::mem::take(&mut self.pre_audio);
        for p in early {
            self.accept_audio(p);
        }
        Ok(())
    }

    fn accept_audio(&mut self, packet: Packet) {
        let (Some(window), Some(cfg)) = (self.window, self.audio.as_ref()) else {
            return;
        };
        let frame = cfg.samples_per_frame;
        let max_fill = timing::max_fill_frames(cfg);
        if !window.needed_at_start(&packet, frame) {
            return;
        }
        if self.audio_base.is_some_and(|base| packet.pts < base) {
            return;
        }
        // Silence in front of this packet: back to the first video frame if
        // it is the first packet, over the hole since the previous one
        // otherwise.
        let (fill, fill_from) = match self.last_audio {
            Some((last_pts, last_end)) => {
                if packet.pts <= last_pts {
                    self.drop_audio(packet.pts, "its timestamp does not increase");
                    return;
                }
                let fill = timing::hole_frames(last_end, packet.pts, frame);
                if fill > max_fill {
                    self.drop_audio(packet.pts, "it follows a hole too long to fill");
                    return;
                }
                (fill, last_end)
            }
            None => {
                let lead = timing::lead_in_frames(window.target, packet.pts, frame);
                let lead = if lead > max_fill { 0 } else { lead };
                let back = i64::try_from(lead).unwrap_or(0) * i64::from(frame);
                (lead, packet.pts - back)
            }
        };
        if fill > 0 {
            if let Some(silent) = &self.silent {
                let mut pts = fill_from;
                for _ in 0..fill {
                    self.pending_audio.push_back(Packet {
                        track: Track::Audio,
                        pts,
                        dts: pts,
                        duration: frame,
                        sync: SyncPoint::Yes,
                        data: Arc::clone(silent),
                    });
                    pts += i64::from(frame);
                }
                self.silent_frames += fill;
                tracing::info!(
                    frames = fill,
                    before = packet.pts,
                    "recording: missing audio replaced by silence"
                );
            } else if let Some(skipped) = self.log.pass() {
                tracing::warn!(
                    pts = packet.pts,
                    frames = fill,
                    skipped,
                    "recording: hole in the audio cannot be filled for this channel layout"
                );
            }
        }
        let end = packet.pts + i64::from(timing::packet_samples(&packet, frame));
        self.last_audio = Some((packet.pts, end));
        self.pending_audio.push_back(packet);
    }

    /// Appends to the pending write.
    fn write(&mut self, bytes: &[u8]) {
        self.frag.extend_from_slice(bytes);
        self.pos += len64(bytes.len());
    }

    /// Writes the pending bytes, which start at file position `at`, with one
    /// call and syncs them to disk.
    fn commit(&mut self, at: u64) -> Result<(), Error> {
        self.out.seek(SeekFrom::Start(at))?;
        self.out.write_all(&self.frag)?;
        self.frag.clear();
        self.out.sync_data()?;
        Ok(())
    }

    fn mark(&self) -> Mark {
        Mark {
            pos: self.pos,
            video_samples: self.v_index.sample_count(),
            audio_samples: self.a_index.sample_count(),
            audio_time: self.audio_time,
            first_audio_pts: self.first_audio_pts,
        }
    }

    /// Forgets everything written since `mark` and cuts the file back to
    /// it, so the file again ends with a complete fragment.
    fn rollback(&mut self, mark: Mark) {
        self.frag.clear();
        while self.marks.back().is_some_and(|m| m.pos >= mark.pos) {
            self.marks.pop_back();
        }
        self.v_index.truncate(mark.video_samples);
        self.a_index.truncate(mark.audio_samples);
        self.audio_time = mark.audio_time;
        self.first_audio_pts = mark.first_audio_pts;
        self.pos = mark.pos;
        if let Err(e) = self.out.set_len(mark.pos) {
            tracing::warn!(error = %e, "recording: could not cut the file back to its last fragment");
        }
        self.shared.written_bytes.store(self.pos, Ordering::Release);
        self.shared
            .written_ticks
            .store(self.v_index.total_duration, Ordering::Release);
    }

    /// Writes a fragment. If that fails the fragment is taken back and
    /// writing stops: the file stays complete up to the fragment before.
    fn flush_fragment(&mut self, kind: FragmentKind) {
        let mark = self.mark();
        match self.write_fragment(kind) {
            Ok(true) => {
                if self.marks.len() >= MAX_MARKS {
                    self.marks.pop_front();
                }
                self.marks.push_back(mark);
            }
            Ok(false) => {}
            Err(e) => {
                tracing::error!(error = %e, "recording: writing failed; the recording ends here");
                self.rollback(mark);
                self.write_error = Some(e.to_string());
                let lost = self.pending_video.len() + self.pending_audio.len();
                self.dropped_video += len64(self.pending_video.len());
                self.dropped_audio += len64(self.pending_audio.len());
                self.shared
                    .dropped
                    .fetch_add(len64(lost), Ordering::Relaxed);
                self.pending_video.clear();
                self.pending_audio.clear();
                self.shared.leave_running(RecordingState::Failed);
            }
        }
    }

    /// Assembles and writes one fragment; `Ok(false)` if there was nothing
    /// to write. On an error the caller rolls back.
    fn write_fragment(&mut self, kind: FragmentKind) -> Result<bool, Error> {
        let v0 = self
            .v0
            .ok_or(Error::Internal("fragment before first frame"))?;
        let start_pos = self.pos;
        let count = match kind {
            FragmentKind::Running => self.pending_video.len().saturating_sub(1),
            FragmentKind::Last => self.pending_video.len(),
        };
        if count == 0 && (kind == FragmentKind::Running || self.v_index.sample_count() == 0) {
            return Ok(false);
        }

        // Video samples: duration from the next frame's pts.
        self.frag_video.clear();
        let mut video_bytes = 0u64;
        let video_time = self.v_index.total_duration;
        let mut end_pts =
            v0 + i64::try_from(video_time).map_err(|_| Error::Overflow("duration"))?;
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

        if !self.init_written {
            self.write_init_moov()?;
            self.init_written = true;
        }

        // Audio up to the end of this fragment's video (or, in a last
        // fragment without video, up to the end of the video written).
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
        if count == 0 && audio_count == 0 {
            return Ok(false);
        }

        self.frag_audio.clear();
        let mut audio_bytes = 0u64;
        let frame = self.audio.as_ref().map_or(0, |cfg| cfg.samples_per_frame);
        for i in 0..audio_count {
            let p = self
                .pending_audio
                .get(i)
                .ok_or(Error::Internal("pending audio index"))?;
            let size = u32_field(p.data.len(), "sample size")?;
            self.frag_audio.push(FragSample {
                size,
                duration: timing::packet_samples(p, frame),
                flags: mp4::FLAGS_SYNC,
            });
            audio_bytes += u64::from(size);
        }
        if audio_count > 0 && self.first_audio_pts.is_none() {
            let (first, base) = self
                .pending_audio
                .front()
                .map(|p| p.pts)
                .zip(self.audio_base)
                .ok_or(Error::Internal("audio without an origin"))?;
            self.audio_time =
                u64::try_from(first - base).map_err(|_| Error::Internal("audio before base"))?;
            self.first_audio_pts = Some(first);
        }

        // moof + mdat header.
        let mut trafs = Vec::with_capacity(2);
        if count > 0 {
            trafs.push(Traf {
                track_id: mp4::VIDEO_TRACK_ID,
                base_decode_time: video_time,
                samples: &self.frag_video,
                data_start: 0,
                per_sample_flags: true,
            });
        }
        if audio_count > 0 {
            trafs.push(Traf {
                track_id: mp4::AUDIO_TRACK_ID,
                base_decode_time: self.audio_time,
                samples: &self.frag_audio,
                data_start: video_bytes,
                per_sample_flags: false,
            });
        }
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        let built = mp4::write_moof_and_mdat_header(
            &mut buf,
            self.sequence,
            &trafs,
            video_bytes + audio_bytes,
        );
        drop(trafs);
        if let Err(e) = built {
            self.buf = buf;
            return Err(e);
        }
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
            self.audio_time += u64::from(sample.duration);
        }

        // Make the fragment durable before moving on.
        self.commit(start_pos)?;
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
        Ok(true)
    }

    /// Writes the fragmented `moov`. Decides the audio media origin: the
    /// first queued audio frame (the one that contains the first video
    /// frame's sound, or silence leading up to a late start), or, if no
    /// audio has arrived yet, just far enough before the first frame's sound
    /// that the silence in front of whatever comes later fits on its frame
    /// grid.
    fn write_init_moov(&mut self) -> Result<(), Error> {
        let mut audio_edits = Vec::new();
        if let (Some(cfg), Some(window)) = (&self.audio, self.window) {
            let base = match self.pending_audio.front() {
                Some(p) if p.pts <= window.target => p.pts,
                _ => window.target - i64::from(cfg.samples_per_frame.saturating_sub(1)),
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
            Created::Now,
        )?;
        drop(tracks);
        self.write(buf.as_slice());
        Ok(())
    }

    /// Leaves out everything already written that starts at or after `end`
    /// (video `pts`): the samples stay in the file as unreferenced bytes,
    /// the index no longer lists them.
    fn trim_written(&mut self, end: i64) -> Result<(), Error> {
        let Some(v0) = self.v0 else {
            return Ok(());
        };
        let limit = u64::try_from(end.saturating_sub(v0)).unwrap_or(0);
        let written = self.v_index.sample_count();
        let keep = self
            .v_index
            .sample_times()
            .take(written)
            .take_while(|start| *start < limit)
            .count();
        if keep == written {
            return Ok(());
        }
        self.v_index.truncate(keep);
        // Audio follows: only what starts before the new end of the video.
        if let (Some(cfg), Some(window), Some(first)) =
            (&self.audio, self.window, self.first_audio_pts)
        {
            let video_end = v0
                + i64::try_from(self.v_index.total_duration)
                    .map_err(|_| Error::Overflow("duration"))?;
            let limit = window
                .with_end(video_end, self.video.timescale, cfg)?
                .end
                .map_or(0, |end| u64::try_from(end - first).unwrap_or(0));
            let written = self.a_index.sample_count();
            let keep = self
                .a_index
                .sample_times()
                .take(written)
                .take_while(|start| *start < limit)
                .count();
            if keep < written {
                self.a_index.truncate(keep);
                // Anything still queued is later than what was just cut.
                self.pending_audio.clear();
            }
        }
        Ok(())
    }

    /// Appends the final index and switches the file to the regular layout.
    /// Returns the audio presentation duration (movie timescale); an error
    /// comes with the size of the index that did not fit.
    fn write_final_index(&mut self) -> Result<u64, (Error, u64)> {
        let audio = match (&self.audio, self.window, self.first_audio_pts) {
            (Some(config), Some(window), Some(first)) => Some(FinalAudio {
                config,
                index: &self.a_index,
                media_time: window.target - first,
            }),
            _ => None,
        };
        let moov = finalize::final_moov(&self.video, &self.sequence_header, &self.v_index, audio)
            .map_err(|e| (e, 0))?;
        let len = len64(moov.bytes.len());
        finalize::append_index_and_switch(
            &mut self.out,
            self.slot_pos,
            self.pos,
            moov.bytes.as_slice(),
        )
        .map_err(|e| (e, len))?;
        self.pos += len;
        Ok(moov.audio_duration)
    }

    /// Writes what is still pending and finalises the file, whatever
    /// happened before. See [`super::RecordingWriter::finish`].
    pub(super) fn finish(mut self, end: Option<i64>) -> Result<RecordingSummary, Error> {
        if self.write_error.is_none() && self.v0.is_some() {
            if let Some(end) = end {
                self.pending_video.retain(|(p, _)| p.pts < end);
                if self.pending_video.is_empty()
                    && let Err(e) = self.trim_written(end)
                {
                    tracing::warn!(error = %e, "recording: could not trim to the requested end");
                }
            }
            self.flush_fragment(FragmentKind::Last);
        }
        if self.v_index.sample_count() == 0 {
            // Nothing playable was written: leave no file behind.
            let Self { out, path, .. } = self;
            drop(out);
            remove_empty(&path);
            return Err(Error::NoVideo);
        }

        let mut gave_up = false;
        let audio_duration = loop {
            let (source, needed) = match self.write_final_index() {
                Ok(audio_duration) => break audio_duration,
                Err((Error::Io(e), needed)) => (e, needed),
                Err((e, _)) => return Err(e),
            };
            tracing::error!(error = %source, "recording: could not write the final index");
            // Remove whatever part of the index reached the file.
            if let Err(e) = self.out.set_len(self.pos) {
                tracing::warn!(error = %e, "recording: could not remove the partial index");
            }
            if self.write_error.is_none() {
                self.write_error = Some(source.to_string());
            }
            // On a full disk the index goes where the newest fragments are:
            // a few seconds of recording for a file that plays everywhere.
            // Any other failure leaves the fragments alone.
            let mark = (!gave_up && is_disk_full(&source))
                .then(|| room_for(&self.marks, self.pos, needed))
                .flatten();
            let Some(mark) = mark else {
                self.shared.leave_running(RecordingState::Failed);
                return Err(Error::Unfinalized {
                    path: self.path,
                    source,
                });
            };
            gave_up = true;
            tracing::warn!(
                bytes = self.pos - mark.pos,
                "recording: giving up the newest fragments to make room for the index"
            );
            self.rollback(mark);
        };

        let end = if self.write_error.is_some() {
            RecordingEnd::WriteFailed
        } else {
            match self.shared.state() {
                RecordingState::Overrun => RecordingEnd::QueueFull,
                RecordingState::Discontinuity => RecordingEnd::Discontinuity,
                RecordingState::Failed => RecordingEnd::WriteFailed,
                RecordingState::Running | RecordingState::Finished => RecordingEnd::Finished,
            }
        };
        self.shared.written_bytes.store(self.pos, Ordering::Release);
        Ok(RecordingSummary {
            duration: ticks_to_duration(self.v_index.total_duration, self.video.timescale),
            video_frames: len64(self.v_index.sample_count()),
            audio_frames: len64(self.a_index.sample_count()),
            bytes: self.pos,
            stopped_early: end != RecordingEnd::Finished,
            end,
            audio_duration: ticks_to_duration(audio_duration, self.video.timescale),
            dropped_video: self.dropped_video + self.shared.dropped_in_push.load(Ordering::Relaxed),
            dropped_audio: self.dropped_audio,
            silent_audio_frames: self.silent_frames,
            write_error: self.write_error,
            path: self.path,
        })
    }
}
