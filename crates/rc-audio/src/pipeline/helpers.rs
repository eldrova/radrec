//! Small helpers of the audio thread.

use crate::error::Error;

pub(super) fn f64_from_i64(v: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "frame positions stay far below 2^52"
    )]
    let f = v as f64;
    f
}

/// Hands the start-up result to `AudioPipeline::start_with`, which may have
/// stopped waiting.
pub(super) fn report_ready(
    ready: &std::sync::mpsc::SyncSender<Result<Vec<u8>, Error>>,
    result: Result<Vec<u8>, Error>,
) {
    if ready.send(result).is_err() {
        tracing::warn!("audio pipeline start-up result had no receiver");
    }
}

pub(super) fn f64_to_i64(v: f64) -> i64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "frame positions are far inside i64 range"
    )]
    let i = v.floor() as i64;
    i
}
