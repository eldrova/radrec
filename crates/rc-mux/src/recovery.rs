//! Finishing what a dead process left behind: unfinalised recordings and
//! half-written clips.
//!
//! # Telling an unfinished recording from a finished one
//!
//! Every recording starts with the same 52 bytes: this crate's `ftyp` box
//! and a 16-byte slot. While recording the slot is a `free` box; the clean
//! finish turns it into the header of an `mdat` box that reaches to the
//! `moov` at the end of the file. [`inspect_recording`] reads those bytes
//! (and, for the second form, checks that the `moov` is where the slot says
//! and ends the file), so the application can go through its recordings
//! folder at start-up without a naming convention and without reading more
//! than a few dozen bytes per file.
//!
//! # What [`recover`] does
//!
//! 1. Reads the track setup from the `moov` written with the first fragment.
//! 2. Walks the fragments (`moof` + `mdat`) and rebuilds the sample index
//!    from them, stopping at the first one that is not completely there.
//! 3. Checks the stored samples of the last fragment (after a power cut the
//!    file can have its full length with zeros where data never arrived) and
//!    gives up fragments from the end until one checks out.
//! 4. Cuts the file after the last good fragment, appends the regular
//!    `moov`, syncs, and switches the slot: the same last steps as a clean
//!    finish, with the same guarantee that the file is valid in one form or
//!    the other at every moment.
//!
//! Nothing is written before step 4, and step 4 is only reached when the
//! file is unmistakably a recording of this crate with at least one complete
//! fragment.

pub(crate) mod reader;
mod scan;
pub(crate) mod setup;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use self::reader::{Header, box_header_at, open_exclusive, read_at, read_header, read_init_moov};
use self::scan::{drop_damaged_tail, scan_fragments};
use self::setup::parse_init;
use crate::boxes::len64;
use crate::recording::SLOT_LEN;
use crate::recording::finalize::{self, FinalAudio};
use crate::{Error, clip, mp4, ticks_to_duration, video_sequence_header};

/// What kind of file [`inspect_recording`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingFile {
    /// A recording that was finished: a regular MP4. Nothing to do.
    Finished,
    /// A recording that was never finished, or one that is being written
    /// right now. [`recover`] finishes the former and fails with a sharing
    /// violation, changing nothing, on the latter.
    Unfinished,
    /// Not a file written by this crate's recording writer (clips are not).
    NotARecording,
}

/// The outcome of [`recover`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// The file was a finished recording already; it was not changed.
    AlreadyFinished,
    /// The file is now a regular MP4.
    Recovered(RecoveredRecording),
    /// The recording ended before its first fragment was complete (within
    /// about the first second): there is nothing to play. The file was not
    /// changed; delete it.
    Empty,
}

/// What [`recover`] saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveredRecording {
    /// Duration of the video, which is the duration of the file.
    pub duration: Duration,
    /// How long the audio plays (see `RecordingSummary::audio_duration`).
    pub audio_duration: Duration,
    pub video_frames: u64,
    pub audio_frames: u64,
    /// Size of the file now.
    pub bytes: u64,
    /// Bytes cut off the end: an incomplete or damaged last fragment, or an
    /// index that was never switched to.
    pub discarded_bytes: u64,
}

/// What [`sweep_partial_clips`] did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PartialClips {
    /// Complete clips that now have their final name (the paths given are
    /// the final names).
    pub finished: Vec<PathBuf>,
    /// Half-written clips that were removed.
    pub removed: Vec<PathBuf>,
    /// `.part` files left alone: not written by this crate, complete but
    /// the final name is taken, or in use.
    pub kept: Vec<PathBuf>,
}

/// Tells whether `path` is a recording of this crate and whether it was
/// finished. Reads at most 60 bytes; never changes the file.
///
/// # Errors
/// [`Error::Io`] if the file cannot be opened or read.
pub fn inspect_recording(path: &Path) -> Result<RecordingFile, Error> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    Ok(match read_header(&mut file, len)? {
        Header::Finished => RecordingFile::Finished,
        Header::Unfinished { .. } => RecordingFile::Unfinished,
        Header::Foreign(_) => RecordingFile::NotARecording,
    })
}

/// Turns a recording that was never finished into a regular MP4; see the
/// module docs. Run it on files for which [`inspect_recording`] returns
/// [`RecordingFile::Unfinished`], typically at start-up.
///
/// A finished recording is left exactly as it is
/// ([`Recovery::AlreadyFinished`]).
///
/// # Errors
/// * [`Error::NotARecording`]: the file is not a recording of this crate, or
///   it is damaged in a way this function does not understand. The file was
///   not changed.
/// * [`Error::Io`]: the file could not be opened or read; it was not changed.
///   A recording that is still being written fails here with a sharing
///   violation.
/// * [`Error::Unfinalized`]: writing the index failed (disk full). The file
///   is still an unfinished recording, without its damaged tail; run this
///   again later.
pub fn recover(path: &Path) -> Result<Recovery, Error> {
    let mut file = open_exclusive(path)?;
    let len = file.metadata()?.len();
    let slot_pos = match read_header(&mut file, len)? {
        Header::Finished => return Ok(Recovery::AlreadyFinished),
        Header::Unfinished { slot_pos } => slot_pos,
        Header::Foreign(why) => return Err(Error::NotARecording(why)),
    };

    let init_pos = slot_pos + len64(SLOT_LEN);
    let Some(init) = read_init_moov(&mut file, init_pos, len)? else {
        return Ok(Recovery::Empty);
    };
    let setup = parse_init(&init)?;
    let mut scan = scan_fragments(&mut file, init_pos + len64(init.len()), len, &setup)?;
    drop_damaged_tail(&mut file, &mut scan)?;
    if scan.video.sample_count() == 0 {
        return Ok(Recovery::Empty);
    }

    // Everything that can be refused is decided before the first write.
    let video = setup.video_config(&scan);
    let sequence_header = video_sequence_header(&video)?;
    let audio = setup.audio_config(&scan);
    let final_audio = match (&audio, scan.first_audio_time) {
        (Some(config), Some(first)) => Some(FinalAudio {
            config,
            index: &scan.audio,
            media_time: setup.audio.as_ref().map_or(0, |a| a.media_time)
                - i64::try_from(first).map_err(|_| Error::Overflow("audio time"))?,
        }),
        _ => None,
    };
    let moov = finalize::final_moov(&video, &sequence_header, &scan.video, final_audio)?;

    let finished = (|| -> std::io::Result<()> {
        if scan.end < len {
            file.set_len(scan.end)?;
            file.sync_data()?;
        }
        match finalize::append_index_and_switch(
            &mut file,
            slot_pos,
            scan.end,
            moov.bytes.as_slice(),
        ) {
            Ok(()) => Ok(()),
            Err(Error::Io(e)) => Err(e),
            Err(e) => Err(std::io::Error::other(e.to_string())),
        }
    })();
    if let Err(source) = finished {
        // Back to an unfinished recording that ends with a whole fragment.
        if let Err(e) = file.set_len(scan.end) {
            tracing::warn!(error = %e, "recover: could not remove the partial index");
        }
        return Err(Error::Unfinalized {
            path: path.to_path_buf(),
            source,
        });
    }

    let recovered = RecoveredRecording {
        duration: ticks_to_duration(moov.video_duration, video.timescale),
        audio_duration: ticks_to_duration(moov.audio_duration, video.timescale),
        video_frames: len64(scan.video.sample_count()),
        audio_frames: len64(scan.audio.sample_count()),
        bytes: scan.end + len64(moov.bytes.len()),
        discarded_bytes: len.saturating_sub(scan.end),
    };
    tracing::info!(
        path = %path.display(),
        duration = ?recovered.duration,
        fragments = scan.marks.len(),
        discarded_bytes = recovered.discarded_bytes,
        "recording recovered"
    );
    Ok(Recovery::Recovered(recovered))
}

/// Deals with the `.part` files a killed process (or a failed rename, see
/// [`Error::ClipNotRenamed`]) left in the clip folder `dir`. Call it at
/// start-up, before the first clip is written.
///
/// For every file directly in `dir` whose name ends in `.part`:
///
/// * a complete clip of this crate is renamed to its final name (the name
///   without `.part`), unless a file with that name exists;
/// * an incomplete clip of this crate (it starts with this crate's clip
///   header, or it is empty and named `*.mp4.part`) is removed;
/// * anything else is left alone.
///
/// A clip that is being written at this moment cannot be removed or renamed
/// by this function: [`crate::write_clip_file`] keeps it open without
/// sharing that right.
///
/// # Errors
/// [`Error::Io`] if the directory cannot be read. Problems with single files
/// are logged and the file is listed in [`PartialClips::kept`].
pub fn sweep_partial_clips(dir: &Path) -> Result<PartialClips, Error> {
    let mut result = PartialClips::default();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(target) = part_target(&path) else {
            continue;
        };
        match sweep_one(&path, &target) {
            Ok(Swept::Finished) => result.finished.push(target),
            Ok(Swept::Removed) => result.removed.push(path),
            Ok(Swept::Kept) => result.kept.push(path),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "clip sweep: leaving the file alone");
                result.kept.push(path);
            }
        }
    }
    if !result.finished.is_empty() || !result.removed.is_empty() {
        tracing::info!(
            finished = result.finished.len(),
            removed = result.removed.len(),
            kept = result.kept.len(),
            "clip sweep: partial clips dealt with"
        );
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Swept {
    Finished,
    Removed,
    Kept,
}

/// The final name of a `.part` file, or `None` if `path` is not one.
fn part_target(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".part")?;
    if stem.is_empty() {
        return None;
    }
    Some(path.with_file_name(stem))
}

fn sweep_one(path: &Path, target: &Path) -> std::io::Result<Swept> {
    if !fs::metadata(path)?.is_file() {
        return Ok(Swept::Kept);
    }
    let state = {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        clip_state(&mut file, len, target)?
    };
    match state {
        ClipState::Foreign => Ok(Swept::Kept),
        ClipState::Incomplete => {
            fs::remove_file(path)?;
            Ok(Swept::Removed)
        }
        ClipState::Complete => {
            if target.exists() {
                tracing::warn!(
                    part = %path.display(),
                    "clip sweep: complete clip kept under its .part name; the final name is taken"
                );
                return Ok(Swept::Kept);
            }
            clip::rename_with_retry(path, target)?;
            Ok(Swept::Finished)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipState {
    /// `ftyp`, `moov` and an `mdat` that ends the file: all of it is there.
    Complete,
    /// Starts like a clip of this crate but is not all there.
    Incomplete,
    Foreign,
}

fn clip_state(file: &mut File, len: u64, target: &Path) -> std::io::Result<ClipState> {
    let Ok(ftyp) = mp4::ftyp_bytes(&mp4::CLIP_BRANDS) else {
        return Ok(ClipState::Foreign);
    };
    if len == 0 {
        // Nothing reached the disk yet when the process died. Only the name
        // says whose file it is.
        let ours = target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
        return Ok(if ours {
            ClipState::Incomplete
        } else {
            ClipState::Foreign
        });
    }
    let mut head = vec![0u8; ftyp.len()];
    let got = read_at(file, 0, &mut head)?;
    let head = head.get(..got).unwrap_or(&[]);
    if ftyp.get(..got) != Some(head) {
        return Ok(ClipState::Foreign);
    }
    if got < ftyp.len() {
        return Ok(ClipState::Incomplete);
    }
    let moov_pos = len64(ftyp.len());
    let Some(moov) = box_header_at(file, moov_pos, len)? else {
        return Ok(ClipState::Incomplete);
    };
    if &moov.kind != b"moov" {
        return Ok(ClipState::Foreign);
    }
    let Some(mdat_pos) = moov_pos.checked_add(moov.size) else {
        return Ok(ClipState::Foreign);
    };
    let Some(mdat) = box_header_at(file, mdat_pos, len)? else {
        return Ok(ClipState::Incomplete);
    };
    if &mdat.kind != b"mdat" {
        return Ok(ClipState::Foreign);
    }
    Ok(match mdat_pos.checked_add(mdat.size) {
        Some(end) if end == len => ClipState::Complete,
        Some(end) if end > len => ClipState::Incomplete,
        _ => ClipState::Foreign,
    })
}

#[cfg(test)]
mod tests {
    use super::reader::{boxes, child};
    use super::setup::descriptor;
    use super::*;

    #[test]
    fn descriptors_with_long_and_short_lengths() {
        assert_eq!(descriptor(&[5, 2, 0x11, 0x90], 5), Some(&[0x11, 0x90][..]));
        assert_eq!(
            descriptor(&[5, 0x80, 0x80, 0x80, 2, 0x11, 0x90, 7], 5),
            Some(&[0x11, 0x90][..])
        );
        assert_eq!(descriptor(&[4, 2, 0x11, 0x90], 5), None);
        assert_eq!(descriptor(&[5, 3, 0x11, 0x90], 5), None);
        assert_eq!(descriptor(&[5, 0x80, 0x80, 0x80, 0x80, 2, 0, 0], 5), None);
    }

    #[test]
    fn part_names() {
        assert_eq!(
            part_target(Path::new("clips/a b.mp4.part")),
            Some(PathBuf::from("clips/a b.mp4"))
        );
        assert_eq!(part_target(Path::new("clips/a.mp4")), None);
        assert_eq!(part_target(Path::new("clips/.part")), None);
    }

    #[test]
    fn box_walk_stops_at_a_box_that_does_not_fit() {
        let mut data = Vec::new();
        data.extend_from_slice(&12u32.to_be_bytes());
        data.extend_from_slice(b"abcd");
        data.extend_from_slice(&[1, 2, 3, 4]);
        data.extend_from_slice(&100u32.to_be_bytes());
        data.extend_from_slice(b"efgh");
        let found: Vec<_> = boxes(&data).collect();
        assert_eq!(found, vec![(*b"abcd", &[1u8, 2, 3, 4][..])]);
        assert_eq!(child(&data, b"abcd"), Some(&[1u8, 2, 3, 4][..]));
        assert_eq!(child(&data, b"efgh"), None);
    }
}
