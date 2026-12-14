//! The last two steps that turn a fragmented recording into a regular MP4:
//! building the `moov` with the full index, and the 16-byte switch. Shared
//! by the writer's clean finish and by [`crate::recover`].

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

use rc_core::{AudioTrackConfig, VideoTrackConfig};

use super::SLOT_LEN;
use crate::Error;
use crate::aac::{self, AacRates};
use crate::av1::SequenceHeader;
use crate::boxes::BoxBuf;
use crate::mp4::{self, Created, Edit, MoovKind, SampleEntry, TrackDesc, TrackIndex};
use crate::timing;

/// The audio track of a finished recording.
#[derive(Debug)]
pub(crate) struct FinalAudio<'a> {
    pub config: &'a AudioTrackConfig,
    pub index: &'a TrackIndex,
    /// Where the sound of the first video frame is in the audio media,
    /// counted in samples from its first stored sample. Negative if the
    /// media starts after the first frame (a hole that could not be filled).
    pub media_time: i64,
}

#[derive(Debug)]
pub(crate) struct FinalMoov {
    pub bytes: BoxBuf,
    /// Presentation durations in the movie (video) timescale.
    pub video_duration: u64,
    pub audio_duration: u64,
}

/// Builds the regular `moov` for the given sample tables.
pub(crate) fn final_moov(
    video: &VideoTrackConfig,
    sequence_header: &SequenceHeader,
    v_index: &TrackIndex,
    audio: Option<FinalAudio<'_>>,
) -> Result<FinalMoov, Error> {
    let video_duration = v_index.total_duration;
    let mut tracks = vec![TrackDesc {
        track_id: mp4::VIDEO_TRACK_ID,
        timescale: video.timescale,
        entry: SampleEntry::Av1 {
            config: video,
            sequence_header,
        },
        edits: vec![Edit {
            duration: video_duration,
            media_time: 0,
        }],
        index: v_index,
    }];
    let mut audio_duration = 0;
    if let Some(a) = audio.filter(|a| a.index.sample_count() > 0) {
        let edits = timing::audio_edits(
            a.media_time,
            0,
            a.index.total_duration,
            video_duration,
            a.config.sample_rate,
            video.timescale,
        )?;
        if !edits.is_empty() {
            audio_duration = timing::presentation_duration(&edits);
            tracks.push(TrackDesc {
                track_id: mp4::AUDIO_TRACK_ID,
                timescale: a.config.sample_rate,
                entry: SampleEntry::Aac {
                    config: a.config,
                    asc: aac::checked_asc(a.config)?,
                    rates: AacRates::measured(a.config, &a.index.sizes),
                },
                edits,
                index: a.index,
            });
        }
    }
    let mut bytes = BoxBuf::new();
    mp4::write_moov(
        &mut bytes,
        video.timescale,
        &tracks,
        MoovKind::Regular,
        Created::Now,
    )?;
    Ok(FinalMoov {
        bytes,
        video_duration,
        audio_duration,
    })
}

/// Appends `moov` at `moov_pos` (the end of the last fragment), makes it
/// durable, and only then overwrites the placeholder at `slot_pos` with the
/// `mdat` header that hides the fragments. A failure before the second step
/// leaves a valid fragmented file with some bytes after its last fragment.
pub(crate) fn append_index_and_switch(
    out: &mut File,
    slot_pos: u64,
    moov_pos: u64,
    moov: &[u8],
) -> Result<(), Error> {
    out.seek(SeekFrom::Start(moov_pos))?;
    out.write_all(moov)?;
    out.sync_data()?;

    let mut slot = BoxBuf::new();
    slot.u32(1);
    slot.bytes(b"mdat");
    slot.u64(
        moov_pos
            .checked_sub(slot_pos)
            .ok_or(Error::Internal("index before the placeholder"))?,
    );
    if slot.len() != SLOT_LEN {
        return Err(Error::Internal("slot size"));
    }
    out.seek(SeekFrom::Start(slot_pos))?;
    out.write_all(slot.as_slice())?;
    out.sync_data()?;
    Ok(())
}
