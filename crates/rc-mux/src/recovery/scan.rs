//! Walking the fragments and rebuilding the sample index from them.

use std::fs::File;

use rc_core::SyncPoint;

use super::reader::{MAX_HEADER_BOX, be32, be64, box_header_at, boxes, child, read_at, usize_of};
use super::setup::Setup;
use crate::mp4::{self, FragSample, TrackIndex};
use crate::{Error, av1};

/// Where one fragment starts, in the file and in the indexes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Mark {
    pub(super) pos: u64,
    pub(super) video_samples: usize,
    pub(super) audio_samples: usize,
    /// File offsets of the fragment's video and audio sample data.
    pub(super) video_data: u64,
    pub(super) audio_data: u64,
}

#[derive(Debug, Default)]
pub(super) struct Scan {
    pub(super) video: TrackIndex,
    pub(super) audio: TrackIndex,
    /// Media time of the first audio sample.
    pub(super) first_audio_time: Option<u64>,
    pub(super) marks: Vec<Mark>,
    /// End of the last complete fragment.
    pub(super) end: u64,
}

/// One track's part of a `moof`.
#[derive(Debug, Default)]
pub(super) struct Run {
    pub(super) present: bool,
    pub(super) base_time: u64,
    /// From the start of the `moof`.
    pub(super) data_offset: u64,
    pub(super) samples: Vec<FragSample>,
}

impl Run {
    pub(super) fn bytes(&self) -> u64 {
        self.samples.iter().map(|s| u64::from(s.size)).sum()
    }
}

pub(super) const BAD_FRAGMENT: Error =
    Error::NotARecording("a fragment is not laid out as a recording's");

/// Walks the fragments from `pos` and indexes every complete one.
pub(super) fn scan_fragments(
    file: &mut File,
    mut pos: u64,
    len: u64,
    setup: &Setup,
) -> Result<Scan, Error> {
    let mut scan = Scan {
        end: pos,
        ..Scan::default()
    };
    let mut moof = Vec::new();
    let mut video = Run::default();
    let mut audio = Run::default();
    // Anything but a whole `moof` followed by a whole `mdat` is the end: an
    // incomplete fragment, the index of an interrupted finish, zeros.
    while let Some(header) = box_header_at(file, pos, len)? {
        if &header.kind != b"moof" || header.header != 8 || header.size > MAX_HEADER_BOX {
            break;
        }
        let Some(mdat_pos) = pos.checked_add(header.size).filter(|p| *p < len) else {
            break;
        };
        let Some(mdat) = box_header_at(file, mdat_pos, len)? else {
            break;
        };
        let Some(end) = mdat_pos.checked_add(mdat.size).filter(|end| *end <= len) else {
            break;
        };
        if &mdat.kind != b"mdat" {
            break;
        }
        let size = usize_of(header.size).ok_or(Error::Overflow("box size"))?;
        moof.resize(size, 0);
        if read_at(file, pos, &mut moof)? < size {
            break;
        }
        parse_moof(&moof, &mut video, &mut audio)?;

        // The layout the writer produces: video data from the start of the
        // `mdat` payload, audio data right after it, nothing else.
        let payload = mdat_pos + mdat.header;
        let video_data = if video.present {
            pos + video.data_offset
        } else {
            payload
        };
        let audio_data = video_data + video.bytes();
        if video_data != payload
            || (audio.present && pos + audio.data_offset != audio_data)
            || audio_data + audio.bytes() != end
        {
            return Err(BAD_FRAGMENT);
        }
        // Decode times continue from fragment to fragment.
        if video.present && video.base_time != scan.video.total_duration {
            return Err(BAD_FRAGMENT);
        }
        if audio.present {
            if setup.audio.is_none() {
                return Err(BAD_FRAGMENT);
            }
            let first = *scan.first_audio_time.get_or_insert(audio.base_time);
            if audio.base_time != first + scan.audio.total_duration {
                return Err(BAD_FRAGMENT);
            }
        }

        scan.marks.push(Mark {
            pos,
            video_samples: scan.video.sample_count(),
            audio_samples: scan.audio.sample_count(),
            video_data,
            audio_data,
        });
        scan.video.push_chunk(
            video_data,
            u32::try_from(video.samples.len()).map_err(|_| BAD_FRAGMENT)?,
        );
        for s in &video.samples {
            let sync = if s.flags == mp4::FLAGS_SYNC {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            };
            scan.video.push_sample(s.size, s.duration, sync)?;
        }
        scan.audio.push_chunk(
            audio_data,
            u32::try_from(audio.samples.len()).map_err(|_| BAD_FRAGMENT)?,
        );
        for s in &audio.samples {
            scan.audio.push_sample(s.size, s.duration, SyncPoint::Yes)?;
        }
        pos = end;
        scan.end = end;
    }
    Ok(scan)
}

/// Reads the track runs of a `moof` (the whole box) as this crate's writer
/// lays them out.
pub(super) fn parse_moof(moof: &[u8], video: &mut Run, audio: &mut Run) -> Result<(), Error> {
    for run in [&mut *video, &mut *audio] {
        run.present = false;
        run.samples.clear();
    }
    let body = moof.get(8..).ok_or(BAD_FRAGMENT)?;
    for (kind, traf) in boxes(body) {
        if &kind != b"traf" {
            continue;
        }
        let tfhd = child(traf, b"tfhd").ok_or(BAD_FRAGMENT)?;
        let tfhd_flags = be32(tfhd, 0).ok_or(BAD_FRAGMENT)? & 0x00FF_FFFF;
        let track_id = be32(tfhd, 4).ok_or(BAD_FRAGMENT)?;
        let (run, per_sample_flags) = match (track_id, tfhd_flags) {
            (mp4::VIDEO_TRACK_ID, 0x02_0000) => (&mut *video, true),
            (mp4::AUDIO_TRACK_ID, 0x02_0020) => (&mut *audio, false),
            _ => return Err(BAD_FRAGMENT),
        };
        if run.present {
            return Err(BAD_FRAGMENT);
        }
        let tfdt = child(traf, b"tfdt").ok_or(BAD_FRAGMENT)?;
        run.base_time = match tfdt.first() {
            Some(1) => be64(tfdt, 4),
            Some(0) => be32(tfdt, 4).map(u64::from),
            _ => None,
        }
        .ok_or(BAD_FRAGMENT)?;
        let trun = child(traf, b"trun").ok_or(BAD_FRAGMENT)?;
        let trun_flags = be32(trun, 0).ok_or(BAD_FRAGMENT)? & 0x00FF_FFFF;
        let entry = if per_sample_flags { 12usize } else { 8 };
        if trun_flags != if per_sample_flags { 0x701 } else { 0x301 } {
            return Err(BAD_FRAGMENT);
        }
        let count = be32(trun, 4)
            .and_then(|c| usize::try_from(c).ok())
            .ok_or(BAD_FRAGMENT)?;
        run.data_offset = u64::from(be32(trun, 8).ok_or(BAD_FRAGMENT)?);
        let table = trun.get(12..).ok_or(BAD_FRAGMENT)?;
        if count.checked_mul(entry) != Some(table.len()) {
            return Err(BAD_FRAGMENT);
        }
        for sample in table.chunks_exact(entry) {
            let (Some(duration), Some(size)) = (be32(sample, 0), be32(sample, 4)) else {
                return Err(BAD_FRAGMENT);
            };
            let flags = if per_sample_flags {
                be32(sample, 8).ok_or(BAD_FRAGMENT)?
            } else {
                mp4::FLAGS_SYNC
            };
            run.samples.push(FragSample {
                size,
                duration,
                flags,
            });
        }
        run.present = true;
    }
    if !video.present && !audio.present {
        return Err(BAD_FRAGMENT);
    }
    Ok(())
}

/// Checks the stored samples of the last fragment and gives up fragments
/// from the end until one is intact.
///
/// The writer syncs every fragment before it starts the next, so only the
/// last one can have reached the disk in part. After a power cut such a
/// fragment can be complete in length and structure (the `moof` is at its
/// start) with zeros from some point on. A video sample must be a sequence
/// of whole OBUs, which a run of zeros is not, and an audio frame is never
/// all zeros.
pub(super) fn drop_damaged_tail(file: &mut File, scan: &mut Scan) -> Result<(), Error> {
    let mut data = Vec::new();
    while let Some(mark) = scan.marks.last().copied() {
        let intact = fragment_is_intact(file, scan, mark, &mut data)?;
        if intact {
            break;
        }
        tracing::warn!(
            pos = mark.pos,
            "recover: the last fragment is damaged; leaving it out"
        );
        scan.marks.pop();
        scan.video.truncate(mark.video_samples);
        scan.audio.truncate(mark.audio_samples);
        scan.end = mark.pos;
        if scan.audio.sample_count() == 0 {
            scan.first_audio_time = None;
        }
    }
    Ok(())
}

pub(super) fn fragment_is_intact(
    file: &mut File,
    scan: &Scan,
    mark: Mark,
    data: &mut Vec<u8>,
) -> Result<bool, Error> {
    let video_sizes = scan.video.sizes.get(mark.video_samples..).unwrap_or(&[]);
    let audio_sizes = scan.audio.sizes.get(mark.audio_samples..).unwrap_or(&[]);
    for (start, sizes, is_video) in [
        (mark.video_data, video_sizes, true),
        (mark.audio_data, audio_sizes, false),
    ] {
        let total: u64 = sizes.iter().map(|s| u64::from(*s)).sum();
        let total = usize_of(total).ok_or(Error::Overflow("fragment size"))?;
        data.clear();
        data.try_reserve(total)
            .map_err(|_| Error::Overflow("fragment size"))?;
        data.resize(total, 0);
        if read_at(file, start, data)? < total {
            return Ok(false);
        }
        let mut rest = data.as_slice();
        for size in sizes {
            let size = usize_of(u64::from(*size)).ok_or(Error::Overflow("sample size"))?;
            let Some((sample, tail)) = rest.split_at_checked(size) else {
                return Ok(false);
            };
            rest = tail;
            let ok = if is_video {
                av1::is_stored_sample(sample)
            } else {
                sample.iter().any(|b| *b != 0)
            };
            if !ok {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
