//! Fragment starts: what a recording can be cut back to.

use std::collections::VecDeque;

/// The state to return to when a fragment has to be taken back.
#[derive(Debug, Clone, Copy)]
pub(super) struct Mark {
    pub(super) pos: u64,
    pub(super) video_samples: usize,
    pub(super) audio_samples: usize,
    pub(super) audio_time: u64,
    pub(super) first_audio_pts: Option<i64>,
}

/// Fragment starts remembered: how far back the recording can be cut to
/// make room for the final index on a full disk. The index of a 30-hour
/// recording is about 50 MB; a minute of fragments is more than that.
pub(super) const MAX_MARKS: usize = 64;

pub(super) fn is_disk_full(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

/// The newest fragment start that frees at least `needed` bytes before
/// `end` and still leaves video in the file.
pub(super) fn room_for(marks: &VecDeque<Mark>, end: u64, needed: u64) -> Option<Mark> {
    marks
        .iter()
        .rev()
        .find(|m| m.video_samples > 0 && end.saturating_sub(m.pos) >= needed)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(pos: u64, video_samples: usize) -> Mark {
        Mark {
            pos,
            video_samples,
            audio_samples: 0,
            audio_time: 0,
            first_audio_pts: None,
        }
    }

    #[test]
    fn room_for_the_index_comes_from_the_newest_fragments() {
        let marks: VecDeque<Mark> = [mark(1_000, 0), mark(5_000, 60), mark(9_000, 120)].into();
        // The file ends at 12 000: the last fragment is 3 000 bytes.
        assert_eq!(room_for(&marks, 12_000, 2_500).map(|m| m.pos), Some(9_000));
        assert_eq!(room_for(&marks, 12_000, 3_000).map(|m| m.pos), Some(9_000));
        assert_eq!(room_for(&marks, 12_000, 3_001).map(|m| m.pos), Some(5_000));
        // The first fragment is never given up: nothing would be left.
        assert_eq!(room_for(&marks, 12_000, 7_001).map(|m| m.pos), None);
        assert_eq!(room_for(&VecDeque::new(), 12_000, 1).map(|m| m.pos), None);
    }

    #[test]
    fn only_a_full_disk_counts_as_full() {
        use std::io::{Error, ErrorKind};
        assert!(is_disk_full(&Error::from(ErrorKind::StorageFull)));
        // ERROR_DISK_FULL.
        #[cfg(windows)]
        assert!(is_disk_full(&Error::from_raw_os_error(112)));
        assert!(!is_disk_full(&Error::from(ErrorKind::PermissionDenied)));
        // ERROR_LOCK_VIOLATION.
        #[cfg(windows)]
        assert!(!is_disk_full(&Error::from_raw_os_error(33)));
    }
}
