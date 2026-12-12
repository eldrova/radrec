//! The lossless trim of `rc_mux`, and plain-English texts for its errors.

pub use rc_mux::{Error, Flow, MediaIndex, TrimRange, TrimSummary, read_index, trim_file};

/// Why a file cannot be opened in the editor, for the user.
pub fn open_error_text(error: &Error) -> String {
    match error {
        Error::Unfinished => "This recording is still being written (or was never finished). \
             Stop the recording first, then open it again."
            .to_owned(),
        Error::Unsupported(_) => {
            "This file was not made by RadREC. Only RadREC clips and recordings can be trimmed."
                .to_owned()
        }
        Error::Damaged(what) => format!("The file is damaged ({what})."),
        Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
            "The file does not exist any more.".to_owned()
        }
        Error::Io(e) => format!("The file could not be read: {e}"),
        other => format!("The file cannot be edited: {other}"),
    }
}

/// Why a save failed, for the user.
pub fn save_error_text(error: &Error) -> String {
    match error {
        Error::Exists(path) => format!(
            "{} already exists; nothing was overwritten. Try again.",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
        Error::ClipNotRenamed { part, .. } => format!(
            "The new clip was written but another program kept it busy, so it is still named {}.",
            part.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
        Error::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            "The disk is full. Nothing was saved.".to_owned()
        }
        Error::Io(e) => format!("Writing failed: {e}. Nothing was saved."),
        other => open_error_text(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_as_plain_english() {
        assert!(open_error_text(&Error::Unfinished).contains("still being written"));
        assert!(open_error_text(&Error::Unsupported("x")).contains("not made by RadREC"));
        let missing = Error::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(
            open_error_text(&missing),
            "The file does not exist any more."
        );
        let exists = Error::Exists(std::path::PathBuf::from(r"C:\a\x (trimmed).mp4"));
        assert!(save_error_text(&exists).starts_with("x (trimmed).mp4 already exists"));
    }
}
