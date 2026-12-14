//! ISOBMFF box builders shared by the clip and recording writers.

use std::time::{SystemTime, UNIX_EPOCH};

use rc_core::{AudioTrackConfig, ColorInfo, ColorRange, SyncPoint, Track, VideoTrackConfig};

use crate::Error;
use crate::aac::{self, AacRates};
use crate::av1::SequenceHeader;
use crate::boxes::{BoxBuf, u32_field};
use crate::timing;

pub(crate) const VIDEO_TRACK_ID: u32 = 1;
pub(crate) const AUDIO_TRACK_ID: u32 = 2;

/// `sample_flags` for a sync sample (depends on no other sample).
pub(crate) const FLAGS_SYNC: u32 = 0x0200_0000;
/// `sample_flags` for a non-sync sample (depends on others, is non-sync).
pub(crate) const FLAGS_NON_SYNC: u32 = 0x0101_0000;

/// Sample table of one track, built incrementally.
#[derive(Debug, Default, Clone)]
pub(crate) struct TrackIndex {
    pub sizes: Vec<u32>,
    /// Run-length encoded sample durations: `(count, delta)`.
    pub durations: Vec<(u32, u32)>,
    pub total_duration: u64,
    /// 1-based numbers of sync samples.
    pub sync: Vec<u32>,
    /// `(file offset, sample count)` per chunk.
    pub chunks: Vec<(u64, u32)>,
}

impl TrackIndex {
    pub(crate) fn push_sample(
        &mut self,
        size: u32,
        duration: u32,
        sync: SyncPoint,
    ) -> Result<(), Error> {
        self.sizes.push(size);
        if sync == SyncPoint::Yes {
            self.sync.push(u32_field(self.sizes.len(), "sample count")?);
        }
        match self.durations.last_mut() {
            Some((count, delta)) if *delta == duration => *count += 1,
            _ => self.durations.push((1, duration)),
        }
        self.total_duration += u64::from(duration);
        Ok(())
    }

    pub(crate) fn push_chunk(&mut self, offset: u64, samples: u32) {
        if samples > 0 {
            self.chunks.push((offset, samples));
        }
    }

    pub(crate) fn sample_count(&self) -> usize {
        self.sizes.len()
    }

    /// Start time of every sample, counted from the first one, and the total
    /// at the end: `sample_count() + 1` values.
    pub(crate) fn sample_times(&self) -> impl Iterator<Item = u64> + '_ {
        let mut time = 0u64;
        std::iter::once(0).chain(
            self.durations
                .iter()
                .flat_map(|(count, delta)| std::iter::repeat_n(*delta, usize_of(*count)))
                .map(move |delta| {
                    time += u64::from(delta);
                    time
                }),
        )
    }

    /// Forgets every sample after the first `samples`. The sample data stays
    /// where it is in the file; it is simply no longer referenced.
    pub(crate) fn truncate(&mut self, samples: usize) {
        if samples >= self.sizes.len() {
            return;
        }
        self.sizes.truncate(samples);
        self.sync.retain(|s| usize_of(*s) <= samples);

        let mut left = samples;
        let mut total = 0u64;
        let mut runs = 0usize;
        for (count, delta) in &mut self.durations {
            if left == 0 {
                break;
            }
            let take = usize_of(*count).min(left);
            *count = u32::try_from(take).unwrap_or(u32::MAX);
            total += u64::from(*count) * u64::from(*delta);
            left -= take;
            runs += 1;
        }
        self.durations.truncate(runs);
        self.total_duration = total;

        let mut left = samples;
        let mut chunks = 0usize;
        for (_, count) in &mut self.chunks {
            if left == 0 {
                break;
            }
            let take = usize_of(*count).min(left);
            *count = u32::try_from(take).unwrap_or(u32::MAX);
            left -= take;
            chunks += 1;
        }
        self.chunks.truncate(chunks);
    }
}

fn usize_of(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// `ftyp` compatible brands of a clip (`ftyp`, `moov`, `mdat`).
pub(crate) const CLIP_BRANDS: [&[u8; 4]; 4] = [b"isom", b"iso2", b"av01", b"mp41"];
/// `ftyp` compatible brands of an H.264 copy (`ftyp`, `moov`, `mdat`).
pub(crate) const AVC_BRANDS: [&[u8; 4]; 4] = [b"isom", b"iso2", b"avc1", b"mp41"];
/// `ftyp` compatible brands of a recording (fragments while recording).
pub(crate) const RECORDING_BRANDS: [&[u8; 4]; 5] = [b"isom", b"iso6", b"iso2", b"av01", b"mp41"];

/// The exact `ftyp` box this crate writes for `brands`.
pub(crate) fn ftyp_bytes(brands: &[&[u8; 4]]) -> Result<Vec<u8>, Error> {
    let mut b = BoxBuf::new();
    write_ftyp(&mut b, brands)?;
    Ok(b.as_slice().to_vec())
}

/// One edit list entry. `media_time == -1` is an empty edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Edit {
    /// In the movie timescale.
    pub duration: u64,
    /// In the media timescale.
    pub media_time: i64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum SampleEntry<'a> {
    Av1 {
        config: &'a VideoTrackConfig,
        sequence_header: &'a SequenceHeader,
    },
    Aac {
        config: &'a AudioTrackConfig,
        asc: &'a [u8],
        rates: AacRates,
    },
    /// H.264 with its parameter sets in the `avcC` record (`avc1`).
    Avc {
        width: u32,
        height: u32,
        color: ColorInfo,
        /// Body of the `avcC` box.
        avcc: &'a [u8],
    },
    /// The sample description of another file, copied byte for byte.
    Copied {
        track: Track,
        /// Body of its `stsd` box.
        stsd: &'a [u8],
        /// Width and height fields of its `tkhd` (16.16).
        tkhd_size: [u32; 2],
    },
}

impl SampleEntry<'_> {
    fn track(&self) -> Track {
        match self {
            Self::Av1 { .. } | Self::Avc { .. } => Track::Video,
            Self::Aac { .. } => Track::Audio,
            Self::Copied { track, .. } => *track,
        }
    }
}

#[derive(Debug)]
pub(crate) struct TrackDesc<'a> {
    pub track_id: u32,
    pub timescale: u32,
    pub entry: SampleEntry<'a>,
    pub edits: Vec<Edit>,
    pub index: &'a TrackIndex,
}

/// Whether the `moov` describes samples itself or announces fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoovKind {
    Regular,
    Fragmented,
}

pub(crate) fn write_ftyp(b: &mut BoxBuf, compatible: &[&[u8; 4]]) -> Result<(), Error> {
    b.begin(b"ftyp");
    b.bytes(b"isom");
    b.u32(0x200);
    for brand in compatible {
        b.bytes(*brand);
    }
    b.end()
}

/// Seconds since 1904-01-01, the ISOBMFF epoch.
fn mp4_time() -> u64 {
    const OFFSET_1904_TO_1970: u64 = 2_082_844_800;
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() + OFFSET_1904_TO_1970)
}

const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// The creation time of a movie and of its tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Created {
    /// A new clip or recording: now.
    Now,
    /// A copy made from a file keeps the time that file was made, in seconds
    /// since 1904-01-01, so the copy still says when it was recorded.
    At(u64),
}

/// What the three headers of a movie say about when it was made and written.
#[derive(Debug, Clone, Copy)]
struct Times {
    created: u64,
    modified: u64,
}

impl Times {
    /// Whether the 64-bit layout of a header is needed.
    fn wide(self) -> bool {
        self.created.max(self.modified) > u64::from(u32::MAX)
    }
}

pub(crate) fn write_moov(
    b: &mut BoxBuf,
    movie_timescale: u32,
    tracks: &[TrackDesc<'_>],
    kind: MoovKind,
    created: Created,
) -> Result<(), Error> {
    let modified = mp4_time();
    let now = Times {
        created: match created {
            Created::Now => modified,
            Created::At(time) => time,
        },
        modified,
    };
    let movie_duration = tracks
        .iter()
        .map(|t| timing::presentation_duration(&t.edits))
        .max()
        .unwrap_or(0);
    b.begin(b"moov");

    let v1 = movie_duration > u64::from(u32::MAX) || now.wide();
    b.begin_full(b"mvhd", u8::from(v1), 0);
    write_times(b, u8::from(v1), now, movie_timescale, movie_duration)?;
    b.u32(0x0001_0000); // rate 1.0
    b.u16(0x0100); // volume 1.0
    b.zeros(10);
    for m in UNITY_MATRIX {
        b.u32(m);
    }
    b.zeros(24);
    let next_id = tracks.iter().map(|t| t.track_id).max().unwrap_or(0) + 1;
    b.u32(next_id);
    b.end()?;

    for track in tracks {
        write_trak(b, track, now, kind)?;
    }

    if kind == MoovKind::Fragmented {
        b.begin(b"mvex");
        for track in tracks {
            b.begin_full(b"trex", 0, 0);
            b.u32(track.track_id);
            b.u32(1); // sample description index
            b.u32(0);
            b.u32(0);
            b.u32(0);
            b.end()?;
        }
        b.end()?;
    }
    b.end()
}

/// creation, modification, timescale, duration (version 0 or 1 layout).
fn write_times(
    b: &mut BoxBuf,
    version: u8,
    now: Times,
    timescale: u32,
    duration: u64,
) -> Result<(), Error> {
    if version == 1 {
        b.u64(now.created);
        b.u64(now.modified);
        b.u32(timescale);
        b.u64(duration);
    } else {
        b.u32(u32::try_from(now.created).map_err(|_| Error::Overflow("time"))?);
        b.u32(u32::try_from(now.modified).map_err(|_| Error::Overflow("time"))?);
        b.u32(timescale);
        b.u32(u32::try_from(duration).map_err(|_| Error::Overflow("duration"))?);
    }
    Ok(())
}

fn write_trak(b: &mut BoxBuf, t: &TrackDesc<'_>, now: Times, kind: MoovKind) -> Result<(), Error> {
    let is_video = t.entry.track() == Track::Video;
    let duration = timing::presentation_duration(&t.edits);
    b.begin(b"trak");

    let v1 = duration > u64::from(u32::MAX) || now.wide();
    b.begin_full(b"tkhd", u8::from(v1), 0x3); // enabled, in movie
    if v1 {
        b.u64(now.created);
        b.u64(now.modified);
        b.u32(t.track_id);
        b.u32(0);
        b.u64(duration);
    } else {
        b.u32(u32::try_from(now.created).map_err(|_| Error::Overflow("time"))?);
        b.u32(u32::try_from(now.modified).map_err(|_| Error::Overflow("time"))?);
        b.u32(t.track_id);
        b.u32(0);
        b.u32(u32::try_from(duration).map_err(|_| Error::Overflow("duration"))?);
    }
    b.zeros(8);
    b.u16(0); // layer
    b.u16(0); // alternate group
    b.u16(if is_video { 0 } else { 0x0100 });
    b.u16(0);
    for m in UNITY_MATRIX {
        b.u32(m);
    }
    match &t.entry {
        SampleEntry::Av1 { config, .. } => {
            b.u32(fixed_16_16(config.width)?);
            b.u32(fixed_16_16(config.height)?);
        }
        SampleEntry::Avc { width, height, .. } => {
            b.u32(fixed_16_16(*width)?);
            b.u32(fixed_16_16(*height)?);
        }
        SampleEntry::Aac { .. } => {
            b.u32(0);
            b.u32(0);
        }
        SampleEntry::Copied { tkhd_size, .. } => {
            for v in tkhd_size {
                b.u32(*v);
            }
        }
    }
    b.end()?;

    if !t.edits.is_empty() {
        b.begin(b"edts");
        let v1 = t
            .edits
            .iter()
            .any(|e| e.duration > u64::from(u32::MAX) || i32::try_from(e.media_time).is_err());
        b.begin_full(b"elst", u8::from(v1), 0);
        b.u32(u32_field(t.edits.len(), "edit count")?);
        for e in &t.edits {
            if v1 {
                b.u64(e.duration);
                b.i64(e.media_time);
            } else {
                b.u32(u32::try_from(e.duration).map_err(|_| Error::Overflow("edit"))?);
                b.i32(i32::try_from(e.media_time).map_err(|_| Error::Overflow("edit"))?);
            }
            b.u16(1); // media rate 1.0
            b.u16(0);
        }
        b.end()?;
        b.end()?;
    }

    b.begin(b"mdia");
    let media_duration = t.index.total_duration;
    let v1 = media_duration > u64::from(u32::MAX) || now.wide();
    b.begin_full(b"mdhd", u8::from(v1), 0);
    write_times(b, u8::from(v1), now, t.timescale, media_duration)?;
    b.u16(0x55C4); // language "und"
    b.u16(0);
    b.end()?;

    b.begin_full(b"hdlr", 0, 0);
    b.u32(0);
    if is_video {
        b.bytes(b"vide");
    } else {
        b.bytes(b"soun");
    }
    b.zeros(12);
    if is_video {
        b.bytes(b"VideoHandler\0");
    } else {
        b.bytes(b"SoundHandler\0");
    }
    b.end()?;

    b.begin(b"minf");
    if is_video {
        b.begin_full(b"vmhd", 0, 1);
        b.zeros(8);
    } else {
        b.begin_full(b"smhd", 0, 0);
        b.zeros(4);
    }
    b.end()?;
    b.begin(b"dinf");
    b.begin_full(b"dref", 0, 0);
    b.u32(1);
    b.begin_full(b"url ", 0, 1); // media is in this file
    b.end()?;
    b.end()?;
    b.end()?;

    b.begin(b"stbl");
    write_stsd(b, &t.entry)?;
    write_sample_tables(b, t.index, t.entry.track(), kind)?;
    b.end()?; // stbl
    b.end()?; // minf
    b.end()?; // mdia
    b.end() // trak
}

fn fixed_16_16(v: u32) -> Result<u32, Error> {
    v.checked_mul(0x1_0000)
        .ok_or(Error::Overflow("track dimensions"))
}

fn write_stsd(b: &mut BoxBuf, entry: &SampleEntry<'_>) -> Result<(), Error> {
    if let SampleEntry::Copied { stsd, .. } = entry {
        b.begin(b"stsd");
        b.bytes(stsd);
        return b.end();
    }
    b.begin_full(b"stsd", 0, 0);
    b.u32(1);
    match entry {
        SampleEntry::Av1 {
            config,
            sequence_header,
        } => {
            b.begin(b"av01");
            b.zeros(6);
            b.u16(1); // data reference index
            b.zeros(16);
            b.u16(u16::try_from(config.width).map_err(|_| Error::Overflow("width"))?);
            b.u16(u16::try_from(config.height).map_err(|_| Error::Overflow("height"))?);
            b.u32(0x0048_0000); // 72 dpi
            b.u32(0x0048_0000);
            b.u32(0);
            b.u16(1); // frame count
            // Compressor name: a 32-byte, length-prefixed field.
            b.u8(10);
            b.bytes(b"AOM Coding");
            b.zeros(21);
            b.u16(0x0018); // depth
            b.u16(0xFFFF); // pre_defined = -1

            b.begin(b"av1C");
            b.bytes(&sequence_header.av1c_record());
            b.end()?;

            b.begin(b"colr");
            b.bytes(b"nclx");
            b.u16(u16::from(config.color.primaries));
            b.u16(u16::from(config.color.transfer));
            b.u16(u16::from(config.color.matrix));
            b.u8(match config.color.range {
                ColorRange::Full => 0x80,
                ColorRange::Limited => 0,
            });
            b.end()?;

            b.begin(b"pasp");
            b.u32(1);
            b.u32(1);
            b.end()?;
            b.end()?;
        }
        SampleEntry::Avc {
            width,
            height,
            color,
            avcc,
        } => {
            b.begin(b"avc1");
            b.zeros(6);
            b.u16(1); // data reference index
            b.zeros(16);
            b.u16(u16::try_from(*width).map_err(|_| Error::Overflow("width"))?);
            b.u16(u16::try_from(*height).map_err(|_| Error::Overflow("height"))?);
            b.u32(0x0048_0000); // 72 dpi
            b.u32(0x0048_0000);
            b.u32(0);
            b.u16(1); // frame count
            // Compressor name: a 32-byte, length-prefixed field.
            b.u8(10);
            b.bytes(b"AVC Coding");
            b.zeros(21);
            b.u16(0x0018); // depth
            b.u16(0xFFFF); // pre_defined = -1

            b.begin(b"avcC");
            b.bytes(avcc);
            b.end()?;

            b.begin(b"colr");
            b.bytes(b"nclx");
            b.u16(u16::from(color.primaries));
            b.u16(u16::from(color.transfer));
            b.u16(u16::from(color.matrix));
            b.u8(match color.range {
                ColorRange::Full => 0x80,
                ColorRange::Limited => 0,
            });
            b.end()?;

            b.begin(b"pasp");
            b.u32(1);
            b.u32(1);
            b.end()?;
            b.end()?;
        }
        SampleEntry::Aac { config, asc, rates } => {
            b.begin(b"mp4a");
            b.zeros(6);
            b.u16(1);
            b.zeros(8);
            b.u16(config.channels);
            b.u16(16);
            b.u16(0);
            b.u16(0);
            let rate = u32::try_from(u64::from(config.sample_rate) << 16)
                .map_err(|_| Error::Overflow("sample rate"))?;
            b.u32(rate);
            aac::write_esds(b, asc, *rates)?;
            b.end()?;
        }
        // Written whole above.
        SampleEntry::Copied { .. } => {}
    }
    b.end()
}

fn write_sample_tables(
    b: &mut BoxBuf,
    index: &TrackIndex,
    track: Track,
    kind: MoovKind,
) -> Result<(), Error> {
    b.begin_full(b"stts", 0, 0);
    b.u32(u32_field(index.durations.len(), "stts entries")?);
    for (count, delta) in &index.durations {
        b.u32(*count);
        b.u32(*delta);
    }
    b.end()?;

    if track == Track::Video && kind == MoovKind::Regular && index.sample_count() > 0 {
        b.begin_full(b"stss", 0, 0);
        b.u32(u32_field(index.sync.len(), "stss entries")?);
        for s in &index.sync {
            b.u32(*s);
        }
        b.end()?;
    }

    b.begin_full(b"stsc", 0, 0);
    let entries_pos = b.len();
    b.u32(0);
    let mut entries = 0u32;
    let mut last: Option<u32> = None;
    for (i, (_, samples)) in index.chunks.iter().enumerate() {
        if last != Some(*samples) {
            b.u32(u32_field(i + 1, "chunk count")?);
            b.u32(*samples);
            b.u32(1);
            entries += 1;
            last = Some(*samples);
        }
    }
    b.patch_u32(entries_pos, entries)?;
    b.end()?;

    b.begin_full(b"stsz", 0, 0);
    b.u32(0);
    b.u32(u32_field(index.sizes.len(), "sample count")?);
    for s in &index.sizes {
        b.u32(*s);
    }
    b.end()?;

    let need_co64 = index
        .chunks
        .iter()
        .any(|(offset, _)| *offset > u64::from(u32::MAX));
    if need_co64 {
        b.begin_full(b"co64", 0, 0);
        b.u32(u32_field(index.chunks.len(), "chunk count")?);
        for (offset, _) in &index.chunks {
            b.u64(*offset);
        }
    } else {
        b.begin_full(b"stco", 0, 0);
        b.u32(u32_field(index.chunks.len(), "chunk count")?);
        for (offset, _) in &index.chunks {
            b.u32(u32::try_from(*offset).map_err(|_| Error::Overflow("chunk offset"))?);
        }
    }
    b.end()
}

/// One sample of a movie fragment run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FragSample {
    pub size: u32,
    pub duration: u32,
    pub flags: u32,
}

/// One track fragment: samples whose data is stored contiguously in the
/// fragment's `mdat`, starting `data_start` bytes into its payload.
#[derive(Debug)]
pub(crate) struct Traf<'a> {
    pub track_id: u32,
    pub base_decode_time: u64,
    pub samples: &'a [FragSample],
    pub data_start: u64,
    /// Write per-sample flags (video) or one default (audio: all sync).
    pub per_sample_flags: bool,
}

/// Appends a `moof` box followed by the header of the `mdat` that carries
/// `payload` bytes. Data offsets in the `trun` boxes are relative to the
/// start of the `moof` (`default-base-is-moof`).
pub(crate) fn write_moof_and_mdat_header(
    b: &mut BoxBuf,
    sequence: u32,
    trafs: &[Traf<'_>],
    payload: u64,
) -> Result<(), Error> {
    let moof_start = b.len();
    b.begin(b"moof");
    b.begin_full(b"mfhd", 0, 0);
    b.u32(sequence);
    b.end()?;
    let mut patches = Vec::with_capacity(trafs.len());
    for t in trafs {
        b.begin(b"traf");
        if t.per_sample_flags {
            b.begin_full(b"tfhd", 0, 0x02_0000);
            b.u32(t.track_id);
        } else {
            b.begin_full(b"tfhd", 0, 0x02_0020);
            b.u32(t.track_id);
            b.u32(FLAGS_SYNC);
        }
        b.end()?;
        b.begin_full(b"tfdt", 1, 0);
        b.u64(t.base_decode_time);
        b.end()?;
        let flags = if t.per_sample_flags { 0x701 } else { 0x301 };
        b.begin_full(b"trun", 0, flags);
        b.u32(u32_field(t.samples.len(), "trun sample count")?);
        patches.push((b.len(), t.data_start));
        b.u32(0); // data_offset, patched below
        for s in t.samples {
            b.u32(s.duration);
            b.u32(s.size);
            if t.per_sample_flags {
                b.u32(s.flags);
            }
        }
        b.end()?;
        b.end()?;
    }
    b.end()?;
    let moof_len = crate::boxes::len64(b.len() - moof_start);
    let header_len = b.mdat_header(payload);
    for (pos, data_start) in patches {
        let offset = u32::try_from(moof_len + header_len + data_start)
            .map_err(|_| Error::Overflow("fragment data offset"))?;
        b.patch_u32(pos, offset)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> TrackIndex {
        let mut t = TrackIndex::default();
        // Three chunks of 4, 3 and 5 samples; sample 6 lasts twice as long.
        let mut n = 0u32;
        for (offset, count) in [(100u64, 4u32), (1_000, 3), (5_000, 5)] {
            t.push_chunk(offset, count);
            for _ in 0..count {
                n += 1;
                let sync = if n % 5 == 1 {
                    SyncPoint::Yes
                } else {
                    SyncPoint::No
                };
                t.push_sample(10 + n, if n == 6 { 2_000 } else { 1_000 }, sync)
                    .unwrap();
            }
        }
        t
    }

    #[test]
    fn sample_times_follow_the_durations() {
        let t = index();
        let times: Vec<u64> = t.sample_times().collect();
        assert_eq!(times.len(), 13);
        assert_eq!(&times[..8], [0, 1000, 2000, 3000, 4000, 5000, 7000, 8000]);
        assert_eq!(times[12], t.total_duration);
        assert_eq!(t.total_duration, 13_000);
    }

    #[test]
    fn truncate_keeps_a_consistent_prefix() {
        for keep in 0..=13 {
            let full = index();
            let mut t = full.clone();
            t.truncate(keep);
            let kept = keep.min(12);
            assert_eq!(t.sample_count(), kept);
            assert_eq!(t.sizes[..], full.sizes[..kept]);
            let per_chunk: usize = t.chunks.iter().map(|c| c.1 as usize).sum();
            assert_eq!(per_chunk, kept);
            assert!(t.chunks.iter().all(|c| c.1 > 0));
            let from_runs: usize = t.durations.iter().map(|d| d.0 as usize).sum();
            assert_eq!(from_runs, kept);
            assert_eq!(
                t.total_duration,
                full.sample_times().nth(kept).unwrap(),
                "keep {keep}"
            );
            assert_eq!(t.sample_times().count(), kept + 1);
            let sync: Vec<u32> = [1u32, 6, 11]
                .into_iter()
                .filter(|s| *s as usize <= kept)
                .collect();
            assert_eq!(t.sync, sync);
        }
        let mut t = index();
        t.truncate(5);
        assert_eq!(t.chunks, vec![(100, 4), (1_000, 1)]);
        assert_eq!(t.durations, vec![(5, 1_000)]);
    }
}
