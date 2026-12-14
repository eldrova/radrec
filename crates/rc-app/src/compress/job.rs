//! A compression on a worker thread, with progress and cancel.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use eframe::egui;
use rc_mux::Flow;

use super::goal::Goal;
use super::pipeline::{self, Error, Summary};

/// Progress steps between two repaints of the window (of 1000).
const REPAINT_STEP: u32 = 2;
/// The speed shown is the average over the job, once it has run this long.
const RATE_AFTER: Duration = Duration::from_secs(2);

/// How a compression ended.
#[derive(Debug)]
pub enum Outcome {
    Done(Summary),
    /// The file would not have become smaller; nothing was written.
    NotSmaller,
    Cancelled,
    Failed(String),
}

/// A compression in progress.
#[derive(Debug)]
pub struct Job {
    pub target: PathBuf,
    pub goal: Goal,
    frames: usize,
    started: Instant,
    /// Done so far, in thousandths.
    progress: Arc<AtomicU32>,
    /// Frames encoded so far.
    encoded: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    outcome: Receiver<Outcome>,
}

/// How fast a job runs and how long it still takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub fps: f32,
    pub left: Duration,
}

impl Job {
    pub fn start(
        source: &Path,
        target: PathBuf,
        goal: Goal,
        frames: usize,
        ctx: &egui::Context,
    ) -> anyhow::Result<Self> {
        let (source, ctx) = (source.to_owned(), ctx.clone());
        let progress = Arc::new(AtomicU32::new(0));
        let encoded = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, outcome) = channel();
        let (p, n, c, dst) = (
            Arc::clone(&progress),
            Arc::clone(&encoded),
            Arc::clone(&cancel),
            target.clone(),
        );
        std::thread::Builder::new()
            .name("rc-compress".into())
            .spawn(move || {
                let mut shown = 0u32;
                #[cfg(feature = "diagnostics")]
                let cancel_at = cancel_at();
                let mut report = |progress: pipeline::Progress| {
                    let now = crate::editor::save::thousandths(progress.fraction);
                    p.store(now, Ordering::Release);
                    n.store(progress.done, Ordering::Release);
                    if now >= shown + REPAINT_STEP {
                        shown = now;
                        ctx.request_repaint();
                    }
                    #[cfg(feature = "diagnostics")]
                    if cancel_at.is_some_and(|at| progress.fraction >= at) {
                        c.store(true, Ordering::Release);
                    }
                    if c.load(Ordering::Acquire) {
                        Flow::Stop
                    } else {
                        Flow::Continue
                    }
                };
                let outcome = outcome_of(pipeline::compress(&source, &dst, goal, &mut report));
                if tx.send(outcome).is_err() {
                    tracing::warn!("compression finished after the window closed");
                }
                ctx.request_repaint();
            })?;
        Ok(Self {
            target,
            goal,
            frames,
            started: Instant::now(),
            progress,
            encoded,
            cancel,
            outcome,
        })
    }

    pub fn fraction(&self) -> f32 {
        // At most 1000: exact in f32.
        let p = self.progress.load(Ordering::Acquire).min(1000);
        f32::from(u16::try_from(p).unwrap_or(1000)) / 1000.0
    }

    /// Average speed so far and the time left at that speed. `None` in the first seconds.
    pub fn rate(&self) -> Option<Rate> {
        rate(
            self.encoded.load(Ordering::Acquire),
            self.frames,
            self.started.elapsed(),
        )
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn is_cancelling(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// The outcome once the worker is done.
    pub fn poll(&self) -> Option<Outcome> {
        match self.outcome.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Outcome::Failed(
                "The compression stopped unexpectedly.".to_owned(),
            )),
        }
    }
}

/// `RC_COMPRESS_CANCEL_AT=0.4`: the job cancels itself at that fraction, for tests.
#[cfg(feature = "diagnostics")]
fn cancel_at() -> Option<f32> {
    std::env::var("RC_COMPRESS_CANCEL_AT").ok()?.parse().ok()
}

/// Sorts a finished job's result and logs it.
pub fn outcome_of(result: Result<Summary, Error>) -> Outcome {
    match result {
        Ok(summary) => Outcome::Done(summary),
        Err(Error::Cancelled) => {
            tracing::info!("compression cancelled");
            Outcome::Cancelled
        }
        Err(Error::NotSmaller) => Outcome::NotSmaller,
        Err(error) => {
            tracing::error!(%error, "compression failed");
            Outcome::Failed(error_text(&error))
        }
    }
}

/// Why a file cannot be compressed, for the user.
pub fn open_error_text(error: &rc_mux::Error) -> String {
    use rc_mux::Error as E;
    match error {
        E::Unfinished => "This recording is still being written (or was never finished). Stop \
                          the recording first, then open it again."
            .to_owned(),
        E::Unsupported(_) => {
            "This file was not made by RadREC. Only RadREC clips and recordings can be \
             compressed."
                .to_owned()
        }
        E::Damaged(what) => format!("The file is damaged ({what})."),
        E::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
            "The file does not exist any more.".to_owned()
        }
        E::Io(e) => format!("The file could not be read: {e}"),
        other => format!("The file cannot be compressed: {other}"),
    }
}

/// Why a compression failed, for the user. Nothing is left behind in any of these cases.
fn error_text(error: &Error) -> String {
    use rc_mux::Error as E;
    match error {
        Error::Mux(E::Exists(path)) => format!(
            "{} already exists; nothing was overwritten. Try again.",
            super::file_name(path)
        ),
        Error::Mux(E::ClipNotRenamed { part, .. }) => format!(
            "The new file was written but another program kept it busy, so it is still named {}.",
            super::file_name(part)
        ),
        Error::Mux(E::Io(e)) if e.kind() == std::io::ErrorKind::StorageFull => {
            "The disk is full. Nothing was saved.".to_owned()
        }
        Error::Mux(E::Io(e)) => format!("Writing failed: {e}. Nothing was saved."),
        Error::Mux(other) => open_error_text(other),
        other => format!("{other}. Nothing was saved."),
    }
}

fn rate(encoded: usize, frames: usize, elapsed: Duration) -> Option<Rate> {
    if elapsed < RATE_AFTER || encoded == 0 {
        return None;
    }
    // Frame counts are far below 2^24: exact in f32.
    #[expect(clippy::cast_precision_loss, reason = "a speed for display")]
    let fps = encoded as f32 / elapsed.as_secs_f32();
    #[expect(clippy::cast_precision_loss, reason = "a time for display")]
    let left = frames.saturating_sub(encoded) as f32 / fps;
    Some(Rate {
        fps,
        left: Duration::try_from_secs_f32(left).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_is_the_average_so_far() {
        assert_eq!(rate(100, 3000, Duration::from_secs(1)), None);
        assert_eq!(rate(0, 3000, Duration::from_secs(5)), None);
        let r = rate(600, 3000, Duration::from_secs(10)).unwrap();
        assert!((r.fps - 60.0).abs() < 0.01);
        assert_eq!(r.left.as_secs(), 40);
        assert_eq!(
            rate(3000, 3000, Duration::from_secs(50)).unwrap().left,
            Duration::ZERO
        );
    }

    #[test]
    fn errors_read_as_plain_english() {
        assert!(open_error_text(&rc_mux::Error::Unfinished).contains("still being written"));
        let exists = Error::Mux(rc_mux::Error::Exists(PathBuf::from(
            r"C:\a\x (compressed).mp4",
        )));
        assert!(error_text(&exists).starts_with("x (compressed).mp4 already exists"));
        let other = Error::Other(anyhow::anyhow!("the encoder failed"));
        assert_eq!(error_text(&other), "the encoder failed. Nothing was saved.");
    }
}
