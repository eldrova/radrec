//! Reading the index of a finished clip or recording.
//!
//! Only the layouts this crate writes are accepted:
//!
//! * clip: `ftyp`, `moov`, `mdat`;
//! * finished recording: `ftyp`, `mdat` (64-bit size, the old fragments are
//!   unused bytes inside it), `moov`.
//!
//! Only the box headers and the `moov` are read, never the media data.
//! Anything else is refused: a wrong guess here would silently damage the
//! trimmed copy.

use std::fs::File;
use std::io;
use std::path::Path;

use rc_core::{SyncPoint, Track, rescale};

use crate::Error;
use crate::boxes::len64;
use crate::mp4;
use crate::recovery::reader::{
    Header, be32, be64, box_header_at, boxes, child, fourcc, read_at, read_header, usize_of,
};
use crate::recovery::setup::{media_timescale, parse_av01, parse_mp4a};

/// The largest `moov` read into memory: far more than a day of video needs.
const MAX_INDEX_BOX: u64 = 256 << 20;

/// One stored sample.
#[derive(Debug, Clone, Copy)]
pub(super) struct SourceSample {
    /// Position of the data in the file.
    pub offset: u64,
    pub size: u32,
    /// In the track's timescale.
    pub duration: u32,
    pub sync: SyncPoint,
}

#[derive(Debug)]
pub(super) struct SourceTrack {
    pub timescale: u32,
    /// Body of the `stsd` box, copied into the trimmed file as it is.
    pub stsd: Vec<u8>,
    /// Width and height fields of `tkhd` (16.16).
    pub tkhd_size: [u32; 2],
    pub samples: Vec<SourceSample>,
}

#[derive(Debug)]
pub(super) struct SourceAudio {
    pub track: SourceTrack,
    /// Media position (samples) that plays with the first video frame.
    /// Negative if the sound starts after it.
    pub media_at_zero: i64,
    /// Where the audio stops playing, in the movie timescale.
    pub presentation_end: u64,
}

#[derive(Debug)]
pub(super) struct Source {
    pub file: File,
    pub file_size: u64,
    pub width: u32,
    pub height: u32,
    /// Its timescale is also the movie timescale.
    pub video: SourceTrack,
    pub audio: Option<SourceAudio>,
    /// When the file was made, as its movie header says: seconds since
    /// 1904-01-01.
    pub created: u64,
}

/// Where the sample data may be.
#[derive(Debug, Clone, Copy)]
struct MediaData {
    start: u64,
    end: u64,
}

const DAMAGED_TABLE: Error = Error::Damaged("a sample table is inconsistent");

pub(super) fn open(path: &Path) -> Result<Source, Error> {
    let mut file = File::open(path)?;
    let file_size = file.metadata()?.len();
    let (moov, media) = locate(&mut file, file_size)?;
    parse_moov(file, file_size, &moov, media)
}

/// Finds the `moov` (returned as its body) and the media data.
fn locate(file: &mut File, len: u64) -> Result<(Vec<u8>, MediaData), Error> {
    const FOREIGN: Error = Error::Unsupported("it was not written by this application");
    let clip = mp4::ftyp_bytes(&mp4::CLIP_BRANDS)?;
    let recording = mp4::ftyp_bytes(&mp4::RECORDING_BRANDS)?;
    let mut head = vec![0u8; clip.len().max(recording.len())];
    let got = read_at(file, 0, &mut head)?;
    let head = head.get(..got).unwrap_or(&[]);

    let (ftyp_len, order) = if head.starts_with(&clip) {
        (len64(clip.len()), [*b"moov", *b"mdat"])
    } else if head.starts_with(&recording) {
        match read_header(file, len)? {
            Header::Finished => {}
            // A recording's header that is not finished, or not there yet.
            Header::Unfinished { .. } | Header::Foreign(_) => return Err(Error::Unfinished),
        }
        (len64(recording.len()), [*b"mdat", *b"moov"])
    } else {
        return Err(FOREIGN);
    };

    let mut pos = ftyp_len;
    let mut moov = None;
    let mut media = None;
    for kind in order {
        let found = box_header_at(file, pos, len)?.ok_or(Error::Damaged("it is cut short"))?;
        if found.kind != kind {
            return Err(Error::Unsupported(
                "its layout is not one of this application",
            ));
        }
        let end = pos
            .checked_add(found.size)
            .filter(|end| *end <= len)
            .ok_or(Error::Damaged("it is cut short"))?;
        if &kind == b"moov" {
            if found.size > MAX_INDEX_BOX {
                return Err(Error::Unsupported("its index is too large"));
            }
            let size = usize_of(found.size - found.header).ok_or(Error::Overflow("box size"))?;
            let mut body = vec![0u8; size];
            if read_at(file, pos + found.header, &mut body)? < size {
                return Err(Error::Damaged("it is cut short"));
            }
            moov = Some(body);
        } else {
            media = Some(MediaData {
                start: pos + found.header,
                end,
            });
        }
        pos = end;
    }
    if pos != len {
        return Err(Error::Unsupported("there is data after its last box"));
    }
    moov.zip(media)
        .ok_or(Error::Internal("index or media data not found"))
}

/// A track as read, before its edit list is interpreted.
struct RawTrack<'a> {
    track: SourceTrack,
    /// The one sample entry (its body).
    entry: &'a [u8],
    elst: Option<&'a [u8]>,
}

fn parse_moov(file: File, file_size: u64, moov: &[u8], media: MediaData) -> Result<Source, Error> {
    if child(moov, b"mvex").is_some() {
        return Err(Error::Unfinished);
    }
    let mvhd = child(moov, b"mvhd").ok_or(Error::Damaged("no movie header"))?;
    let movie_timescale = media_timescale(mvhd)
        .filter(|t| *t > 0)
        .ok_or(Error::Damaged("no movie header"))?;
    // The field in front of the timescale, in either layout of the header.
    let created = match mvhd.first() {
        Some(0) => be32(mvhd, 4).map(u64::from),
        _ => be64(mvhd, 4),
    }
    .ok_or(Error::Damaged("no movie header"))?;

    let mut video = None;
    let mut audio = None;
    for (kind, trak) in boxes(moov) {
        if &kind != b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia").ok_or(Error::Damaged("a track without media"))?;
        let handler = child(mdia, b"hdlr").and_then(|h| fourcc(h, 8));
        let (slot, which, entry_kind) = match handler.as_ref() {
            Some(b"vide") => (&mut video, Track::Video, b"av01"),
            Some(b"soun") => (&mut audio, Track::Audio, b"mp4a"),
            _ => {
                return Err(Error::Unsupported(
                    "it has a track that is neither video nor audio",
                ));
            }
        };
        if slot.is_some() {
            return Err(Error::Unsupported("it has more than one track of a kind"));
        }
        *slot = Some(parse_trak(trak, mdia, which, entry_kind, media)?);
    }

    let video = video.ok_or(Error::Unsupported("it has no video"))?;
    if video.track.timescale != movie_timescale {
        return Err(Error::Unsupported("unexpected movie timescale"));
    }
    let format = parse_av01(video.entry, movie_timescale)
        .filter(|v| v.width > 0 && v.height > 0)
        .ok_or(Error::Unsupported("the AV1 description is incomplete"))?;
    let total: u64 = video
        .track
        .samples
        .iter()
        .map(|s| u64::from(s.duration))
        .sum();
    // The writers list the whole video, once, from the start.
    if let Some(elst) = video.elst {
        let edits = parse_elst(elst).ok_or(Error::Damaged("unreadable edit list"))?;
        if edits != [(total, 0)] {
            return Err(Error::Unsupported("its video has an edit list"));
        }
    }
    if video.track.samples.first().map(|s| s.sync) != Some(SyncPoint::Yes) {
        return Err(Error::Damaged("the video does not start with a key frame"));
    }

    let audio = match audio {
        Some(raw) => Some(parse_audio(raw, movie_timescale)?),
        None => None,
    };
    Ok(Source {
        file,
        file_size,
        width: format.width,
        height: format.height,
        video: video.track,
        audio,
        created,
    })
}

fn parse_audio(raw: RawTrack<'_>, movie_timescale: u32) -> Result<SourceAudio, Error> {
    let rate = raw.track.timescale;
    let setup = parse_mp4a(raw.entry, rate, 0)
        .ok_or(Error::Unsupported("the AAC description is incomplete"))?;
    // AudioSpecificConfig: the first five bits are the object type.
    if setup.asc.first().map(|b| b >> 3) != Some(2) {
        return Err(Error::Unsupported("its audio is not AAC-LC"));
    }
    let edits = raw
        .elst
        .and_then(parse_elst)
        .ok_or(Error::Unsupported("its audio has no readable edit list"))?;
    let (gap, duration, media_time) = match edits.as_slice() {
        [(duration, start)] => (0, *duration, *start),
        [(gap, -1), (duration, start)] => (*gap, *duration, *start),
        _ => return Err(Error::Unsupported("unexpected audio edit list")),
    };
    if media_time < 0 || duration == 0 {
        return Err(Error::Unsupported("unexpected audio edit list"));
    }
    let gap_samples = i64::try_from(gap)
        .ok()
        .and_then(|g| rescale(g, movie_timescale, rate))
        .ok_or(Error::Overflow("edit"))?;
    Ok(SourceAudio {
        media_at_zero: media_time
            .checked_sub(gap_samples)
            .ok_or(Error::Overflow("edit"))?,
        presentation_end: gap.checked_add(duration).ok_or(Error::Overflow("edit"))?,
        track: raw.track,
    })
}

/// `(duration, media_time)` of every entry; `None` if the box is cut short or
/// an entry does not play at normal speed.
fn parse_elst(elst: &[u8]) -> Option<Vec<(u64, i64)>> {
    let version = *elst.first()?;
    let count = usize_of(u64::from(be32(elst, 4)?))?;
    let size = match version {
        0 => 12,
        1 => 20,
        _ => return None,
    };
    let body = elst.get(8..)?;
    if body.len() != count.checked_mul(size)? {
        return None;
    }
    body.chunks_exact(size)
        .map(|e| {
            let (duration, media_time, rate) = if version == 0 {
                let media_time = i32::from_be_bytes(e.get(4..8)?.try_into().ok()?);
                (u64::from(be32(e, 0)?), i64::from(media_time), be32(e, 8)?)
            } else {
                let media_time = i64::from_be_bytes(e.get(8..16)?.try_into().ok()?);
                (be64(e, 0)?, media_time, be32(e, 16)?)
            };
            (rate == 0x0001_0000).then_some((duration, media_time))
        })
        .collect()
}

fn parse_trak<'a>(
    trak: &'a [u8],
    mdia: &'a [u8],
    which: Track,
    entry_kind: &[u8; 4],
    media: MediaData,
) -> Result<RawTrack<'a>, Error> {
    let missing = Error::Damaged("a track description is incomplete");
    let tkhd_size = child(trak, b"tkhd")
        .and_then(|t| {
            let at = t.len().checked_sub(8)?;
            Some([be32(t, at)?, be32(t, at + 4)?])
        })
        .ok_or(missing)?;
    let timescale = child(mdia, b"mdhd")
        .and_then(media_timescale)
        .filter(|t| *t > 0)
        .ok_or(Error::Damaged("a track description is incomplete"))?;
    let stbl = child(mdia, b"minf")
        .and_then(|minf| child(minf, b"stbl"))
        .ok_or(Error::Damaged("a track description is incomplete"))?;
    if child(stbl, b"ctts").is_some() {
        return Err(Error::Unsupported("it reorders frames"));
    }
    let stsd = child(stbl, b"stsd").ok_or(Error::Damaged("a track description is incomplete"))?;
    let entry = single_entry(stsd, entry_kind)?;
    let samples = sample_table(stbl, which, media)?;
    Ok(RawTrack {
        track: SourceTrack {
            timescale,
            stsd: stsd.to_vec(),
            tkhd_size,
            samples,
        },
        entry,
        elst: child(trak, b"edts").and_then(|e| child(e, b"elst")),
    })
}

/// The body of the only entry of an `stsd` body.
fn single_entry<'a>(stsd: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8], Error> {
    let entries = stsd.get(8..).unwrap_or(&[]);
    let mut found = boxes(entries);
    match (be32(stsd, 4), found.next()) {
        (Some(1), Some((k, body))) if &k == kind && body.len() + 8 == entries.len() => Ok(body),
        _ => Err(Error::Unsupported("a track is not AV1 or AAC")),
    }
}

/// The entries of a table that is a count followed by `count` items of `size`
/// bytes, starting at `at` in the box body.
fn table(
    body: &[u8],
    at: usize,
    size: usize,
) -> Result<impl ExactSizeIterator<Item = &[u8]>, Error> {
    let count = be32(body, at)
        .and_then(|c| usize_of(u64::from(c)))
        .ok_or(DAMAGED_TABLE)?;
    let items = body.get(at + 4..).ok_or(DAMAGED_TABLE)?;
    if count.checked_mul(size) != Some(items.len()) {
        return Err(DAMAGED_TABLE);
    }
    Ok(items.chunks_exact(size))
}

fn sample_table(stbl: &[u8], which: Track, media: MediaData) -> Result<Vec<SourceSample>, Error> {
    let need = |kind: &[u8; 4]| child(stbl, kind).ok_or(DAMAGED_TABLE);

    // Sizes first: they say how many samples there are, and the box holds
    // four bytes for each, which bounds everything that follows.
    let stsz = need(b"stsz")?;
    if be32(stsz, 4) != Some(0) {
        return Err(Error::Unsupported("unexpected sample size table"));
    }
    let mut samples = table(stsz, 8, 4)?
        .map(|s| {
            let size = be32(s, 0).filter(|s| *s > 0).ok_or(DAMAGED_TABLE)?;
            Ok(SourceSample {
                offset: 0,
                size,
                duration: 0,
                // Without a sync table every sample is one.
                sync: match which {
                    Track::Video => SyncPoint::No,
                    Track::Audio => SyncPoint::Yes,
                },
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    if samples.is_empty() {
        return Err(Error::Damaged("a track has no samples"));
    }

    // Durations.
    let mut rest = samples.iter_mut();
    for run in table(need(b"stts")?, 4, 8)? {
        let count = be32(run, 0).ok_or(DAMAGED_TABLE)?;
        let delta = be32(run, 4).filter(|d| *d > 0).ok_or(DAMAGED_TABLE)?;
        for _ in 0..count {
            rest.next().ok_or(DAMAGED_TABLE)?.duration = delta;
        }
    }
    if rest.next().is_some() {
        return Err(DAMAGED_TABLE);
    }

    // Sync samples.
    if which == Track::Video {
        let mut previous = 0usize;
        for entry in table(need(b"stss")?, 4, 4)? {
            let number = be32(entry, 0)
                .and_then(|n| usize_of(u64::from(n)))
                .filter(|n| *n > previous)
                .ok_or(DAMAGED_TABLE)?;
            samples.get_mut(number - 1).ok_or(DAMAGED_TABLE)?.sync = SyncPoint::Yes;
            previous = number;
        }
    }

    place_samples(stbl, &mut samples, media)?;
    Ok(samples)
}

/// Fills in the file position of every sample from `stsc` and `stco`/`co64`.
fn place_samples(stbl: &[u8], samples: &mut [SourceSample], media: MediaData) -> Result<(), Error> {
    let offsets: Vec<u64> = match (child(stbl, b"stco"), child(stbl, b"co64")) {
        (Some(stco), None) => table(stco, 4, 4)?
            .map(|o| be32(o, 0).map(u64::from).ok_or(DAMAGED_TABLE))
            .collect::<Result<_, _>>()?,
        (None, Some(co64)) => table(co64, 4, 8)?
            .map(|o| be64(o, 0).ok_or(DAMAGED_TABLE))
            .collect::<Result<_, _>>()?,
        _ => return Err(DAMAGED_TABLE),
    };
    let stsc = child(stbl, b"stsc").ok_or(DAMAGED_TABLE)?;
    let mut runs = table(stsc, 4, 12)?
        .map(|e| match (be32(e, 0), be32(e, 4), be32(e, 8)) {
            (Some(first), Some(count), Some(1)) if count > 0 => Ok((first, count)),
            _ => Err(DAMAGED_TABLE),
        })
        .collect::<Result<Vec<_>, Error>>()?
        .into_iter()
        .peekable();

    let mut per_chunk = 0u32;
    let mut previous_first = 0u32;
    let mut rest = samples.iter_mut();
    for (i, chunk_offset) in offsets.iter().enumerate() {
        let number = u32::try_from(i + 1).map_err(|_| Error::Overflow("chunk count"))?;
        if let Some((first, count)) = runs.next_if(|(first, _)| *first <= number) {
            if first <= previous_first {
                return Err(DAMAGED_TABLE);
            }
            previous_first = first;
            per_chunk = count;
        }
        if per_chunk == 0 {
            return Err(DAMAGED_TABLE);
        }
        let mut offset = *chunk_offset;
        for _ in 0..per_chunk {
            let sample = rest.next().ok_or(DAMAGED_TABLE)?;
            let end = offset
                .checked_add(u64::from(sample.size))
                .filter(|end| offset >= media.start && *end <= media.end)
                .ok_or(Error::Damaged("a sample lies outside the media data"))?;
            sample.offset = offset;
            offset = end;
        }
    }
    if rest.next().is_some() || runs.next().is_some() {
        return Err(DAMAGED_TABLE);
    }
    Ok(())
}

/// `io::Error` for a source that ends before a sample the index listed: the
/// file changed while it was being read.
pub(super) fn shrank() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the source file became shorter while it was being read",
    ))
}
