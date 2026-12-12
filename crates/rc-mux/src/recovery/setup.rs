//! The track setup, from the `moov` written with the first fragment.

use std::sync::Arc;

use rc_core::{AudioCodec, AudioTrackConfig, ColorInfo, ColorRange, VideoCodec, VideoTrackConfig};

use super::reader::{be16, be32, boxes, child, fourcc};
use super::scan::Scan;
use crate::Error;

#[derive(Debug)]
pub(super) struct Setup {
    pub(super) video: VideoSetup,
    pub(super) audio: Option<AudioSetup>,
}

#[derive(Debug)]
pub(crate) struct VideoSetup {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) timescale: u32,
    pub(crate) sequence_header: Arc<[u8]>,
    pub(crate) color: ColorInfo,
}

#[derive(Debug)]
pub(crate) struct AudioSetup {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) bitrate: u32,
    pub(crate) asc: Arc<[u8]>,
    /// Where the sound of the first video frame is, in samples from media
    /// time zero of the fragments.
    pub(crate) media_time: i64,
}

impl Setup {
    pub(super) fn video_config(&self, scan: &Scan) -> VideoTrackConfig {
        let frame_duration = scan
            .video
            .durations
            .first()
            .map_or(0, |(_, delta)| *delta)
            .max(1);
        VideoTrackConfig {
            width: self.video.width,
            height: self.video.height,
            timescale: self.video.timescale,
            frame_duration,
            codec: VideoCodec::Av1 {
                sequence_header: Arc::clone(&self.video.sequence_header),
            },
            color: self.video.color,
        }
    }

    pub(super) fn audio_config(&self, scan: &Scan) -> Option<AudioTrackConfig> {
        let a = self.audio.as_ref()?;
        let samples_per_frame = scan
            .audio
            .durations
            .first()
            .map_or(1024, |(_, delta)| *delta)
            .max(1);
        Some(AudioTrackConfig {
            sample_rate: a.sample_rate,
            channels: a.channels,
            samples_per_frame,
            // Already part of `media_time`.
            encoder_delay: 0,
            bitrate: a.bitrate,
            codec: AudioCodec::AacLc {
                audio_specific_config: Arc::clone(&a.asc),
            },
        })
    }
}

pub(super) const BAD_SETUP: Error =
    Error::NotARecording("the track description is not a recording's");

/// `moov` is the whole box, header included.
pub(super) fn parse_init(moov: &[u8]) -> Result<Setup, Error> {
    let body = moov.get(8..).ok_or(BAD_SETUP)?;
    // A recording's first `moov` announces fragments.
    child(body, b"mvex").ok_or(BAD_SETUP)?;
    let mut video = None;
    let mut audio = None;
    for (kind, trak) in boxes(body) {
        if &kind != b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia").ok_or(BAD_SETUP)?;
        let handler = child(mdia, b"hdlr")
            .and_then(|h| fourcc(h, 8))
            .ok_or(BAD_SETUP)?;
        let timescale = child(mdia, b"mdhd")
            .and_then(media_timescale)
            .filter(|t| *t > 0)
            .ok_or(BAD_SETUP)?;
        let stsd = child(mdia, b"minf")
            .and_then(|minf| child(minf, b"stbl"))
            .and_then(|stbl| child(stbl, b"stsd"))
            .ok_or(BAD_SETUP)?;
        // version/flags, entry count, then the one sample entry.
        let entries = stsd.get(8..).ok_or(BAD_SETUP)?;
        match &handler {
            b"vide" => {
                let entry = child(entries, b"av01").ok_or(BAD_SETUP)?;
                video = Some(parse_av01(entry, timescale).ok_or(BAD_SETUP)?);
            }
            b"soun" => {
                let entry = child(entries, b"mp4a").ok_or(BAD_SETUP)?;
                let media_time = match child(trak, b"edts").and_then(|e| child(e, b"elst")) {
                    Some(elst) => first_edit_media_time(elst).ok_or(BAD_SETUP)?,
                    None => 0,
                };
                audio = Some(parse_mp4a(entry, timescale, media_time).ok_or(BAD_SETUP)?);
            }
            _ => return Err(BAD_SETUP),
        }
    }
    Ok(Setup {
        video: video.ok_or(BAD_SETUP)?,
        audio,
    })
}

/// Timescale from an `mdhd` body.
pub(crate) fn media_timescale(mdhd: &[u8]) -> Option<u32> {
    match mdhd.first()? {
        0 => be32(mdhd, 12),
        1 => be32(mdhd, 20),
        _ => None,
    }
}

pub(super) fn first_edit_media_time(elst: &[u8]) -> Option<i64> {
    if be32(elst, 4)? == 0 {
        return Some(0);
    }
    let media_time = match elst.first()? {
        0 => i64::from(i32::from_be_bytes(elst.get(12..16)?.try_into().ok()?)),
        1 => i64::from_be_bytes(elst.get(16..24)?.try_into().ok()?),
        _ => return None,
    };
    (media_time >= 0).then_some(media_time)
}

pub(crate) fn parse_av01(entry: &[u8], timescale: u32) -> Option<VideoSetup> {
    /// Bytes of a visual sample entry before its child boxes.
    const VISUAL_ENTRY: usize = 78;
    let width = u32::from(be16(entry, 24)?);
    let height = u32::from(be16(entry, 26)?);
    let children = entry.get(VISUAL_ENTRY..)?;
    // The record's four fixed bytes, then the sequence header OBU.
    let config_obus = child(children, b"av1C")?.get(4..)?;
    if config_obus.is_empty() {
        return None;
    }
    let colr = child(children, b"colr")?;
    if colr.get(..4)? != b"nclx" {
        return None;
    }
    let code = |at: usize| be16(colr, at).and_then(|v| u8::try_from(v).ok());
    let color = ColorInfo {
        primaries: code(4)?,
        transfer: code(6)?,
        matrix: code(8)?,
        range: if colr.get(10)? & 0x80 != 0 {
            ColorRange::Full
        } else {
            ColorRange::Limited
        },
    };
    Some(VideoSetup {
        width,
        height,
        timescale,
        sequence_header: Arc::from(config_obus),
        color,
    })
}

pub(crate) fn parse_mp4a(entry: &[u8], sample_rate: u32, media_time: i64) -> Option<AudioSetup> {
    /// Bytes of an audio sample entry before its child boxes.
    const AUDIO_ENTRY: usize = 28;
    let channels = be16(entry, 16)?;
    let esds = child(entry.get(AUDIO_ENTRY..)?, b"esds")?;
    // version/flags, then ES_Descriptor { ES_ID, flags, DecoderConfig { ...,
    // DecoderSpecificInfo } }.
    let es = descriptor(esds.get(4..)?, 0x03)?;
    let decoder_config = descriptor(es.get(3..)?, 0x04)?;
    let bitrate = be32(decoder_config, 9)?;
    let asc = descriptor(decoder_config.get(13..)?, 0x05)?;
    Some(AudioSetup {
        sample_rate,
        channels,
        bitrate,
        asc: Arc::from(asc),
        media_time,
    })
}

/// The body of the MPEG-4 descriptor with `tag` at the start of `data`.
pub(super) fn descriptor(data: &[u8], tag: u8) -> Option<&[u8]> {
    if *data.first()? != tag {
        return None;
    }
    let mut len = 0usize;
    let mut pos = 1usize;
    loop {
        let byte = *data.get(pos)?;
        pos += 1;
        len = (len << 7) | usize::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            break;
        }
        if pos > 4 {
            return None;
        }
    }
    data.get(pos..pos.checked_add(len)?)
}
