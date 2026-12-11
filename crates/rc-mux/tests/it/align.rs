//! Measuring audio/video alignment and checking decoded files.

use std::path::Path;

use crate::common::{decode_luma, decode_pcm};
use crate::fixtures::{ALIGN_H, ALIGN_W, FLASH_FRAMES, SAMPLES_PER_FRAME};

/// Mean luma of the right half (flash marker) and left half (frame tag).
pub fn halves(frame: &[u8]) -> (f64, f64) {
    let (mut left, mut right) = (0u64, 0u64);
    for row in frame.as_chunks::<ALIGN_W>().0 {
        let (l, r) = row.split_at(ALIGN_W / 2);
        left += l.iter().map(|v| u64::from(*v)).sum::<u64>();
        right += r.iter().map(|v| u64::from(*v)).sum::<u64>();
    }
    let n = f64::from(u32::try_from(ALIGN_W / 2 * ALIGN_H).unwrap());
    (left as f64 / n, right as f64 / n)
}

/// The stream frame number (mod 50) that a decoded frame shows.
pub fn frame_tag(frame: &[u8]) -> usize {
    let (left, _) = halves(frame);
    let tag = ((left - 40.0) / 3.0).round();
    assert!((0.0..50.0).contains(&tag), "bad tag luma {left}");
    tag as usize
}

/// First sample at or after `from` whose magnitude exceeds a quarter of the
/// beep amplitude.
pub fn onset(pcm: &[i16], from: usize) -> Option<usize> {
    pcm.iter()
        .enumerate()
        .skip(from)
        .find(|(_, s)| s.unsigned_abs() > 4_000)
        .map(|(i, _)| i)
}

#[derive(Debug)]
pub struct Alignment {
    /// Stream frame number of each flash seen in the file.
    pub flashes: Vec<usize>,
    /// Audio onset minus flash time, in samples, for each flash.
    pub offsets: Vec<i64>,
}

/// Decodes `path` (cut from the alignment stream starting at stream frame
/// `first_frame`) and measures, for every flash in it, how far the beep
/// onset is from the flash frame's presentation time.
pub fn measure(path: &Path, first_frame: usize) -> Alignment {
    let frames = decode_luma(path, &[], ALIGN_W, ALIGN_H);
    let pcm = decode_pcm(path);
    let mut flashes = Vec::new();
    let mut offsets = Vec::new();
    for (j, f) in frames.iter().enumerate() {
        // Every decoded frame must be the right stream frame.
        assert_eq!(
            frame_tag(f),
            (first_frame + j) % 50,
            "frame {j} shows the wrong picture"
        );
        let (_, right) = halves(f);
        if right > 128.0 {
            let stream_frame = first_frame + j;
            assert!(
                FLASH_FRAMES.contains(&stream_frame),
                "unexpected flash at {stream_frame}"
            );
            let expected = j * SAMPLES_PER_FRAME;
            // A beep is 2400 samples; search from half a beep early.
            if let Some(at) = onset(&pcm, expected.saturating_sub(1200))
                && at < expected + 2400
            {
                flashes.push(stream_frame);
                offsets.push(i64::try_from(at).unwrap() - i64::try_from(expected).unwrap());
            }
        }
    }
    // Every flash inside the file must have been found, with its beep.
    let expected: Vec<usize> = FLASH_FRAMES
        .iter()
        .copied()
        .filter(|f| *f >= first_frame && *f < first_frame + frames.len())
        .collect();
    assert_eq!(flashes, expected, "flashes or beeps missing");
    Alignment { flashes, offsets }
}
