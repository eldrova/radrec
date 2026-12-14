//! Saving the selection as a new file on a worker thread, with progress and cancel.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use eframe::egui;

use super::backend::{self, Error, Flow, TrimRange, TrimSummary};

/// Progress steps between two repaints of the window (of 1000).
const REPAINT_STEP: u32 = 5;

/// How a save ended.
#[derive(Debug)]
pub enum Outcome {
    Saved(TrimSummary),
    Cancelled,
    Failed(String),
}

/// A save in progress.
#[derive(Debug)]
pub struct Saving {
    pub target: PathBuf,
    /// Done so far, in thousandths.
    progress: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    done: Receiver<Outcome>,
}

impl Saving {
    pub fn start(
        source: &std::path::Path,
        target: PathBuf,
        ranges: Vec<TrimRange>,
        ctx: &egui::Context,
    ) -> anyhow::Result<Self> {
        let (source, ctx) = (source.to_owned(), ctx.clone());
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, done) = channel();
        let (p, c, dst) = (Arc::clone(&progress), Arc::clone(&cancel), target.clone());
        std::thread::Builder::new()
            .name("rc-editor-save".into())
            .spawn(move || {
                tracing::info!(src = %source.display(), dst = %dst.display(), ?ranges, "saving trimmed copy");
                let mut shown = 0u32;
                #[cfg(feature = "diagnostics")]
                let slow = super::script::slow_save();
                let mut report = |fraction: f32| {
                    #[cfg(feature = "diagnostics")]
                    if let Some(pause) = slow {
                        std::thread::sleep(pause);
                    }
                    let now = thousandths(fraction);
                    p.store(now, Ordering::Release);
                    if now >= shown + REPAINT_STEP {
                        shown = now;
                        ctx.request_repaint();
                    }
                    if c.load(Ordering::Acquire) {
                        Flow::Stop
                    } else {
                        Flow::Continue
                    }
                };
                let result = backend::trim_file(&source, &dst, &ranges, &mut report);
                let outcome = match result {
                    Ok(summary) => {
                        tracing::info!(?summary, "trimmed copy saved");
                        Outcome::Saved(summary)
                    }
                    Err(Error::Cancelled) => {
                        tracing::info!("save cancelled");
                        Outcome::Cancelled
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "save failed");
                        Outcome::Failed(backend::save_error_text(&e))
                    }
                };
                if tx.send(outcome).is_err() {
                    tracing::warn!("save finished after the window closed");
                }
                ctx.request_repaint();
            })?;
        Ok(Self {
            target,
            progress,
            cancel,
            done,
        })
    }

    pub fn fraction(&self) -> f32 {
        // At most 1000: exact in f32.
        let p = self.progress.load(Ordering::Acquire).min(1000);
        f32::from(u16::try_from(p).unwrap_or(1000)) / 1000.0
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn is_cancelling(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// The outcome once the worker is done.
    pub fn poll(&self) -> Option<Outcome> {
        match self.done.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Outcome::Failed("the save stopped unexpectedly".to_owned()))
            }
        }
    }
}

/// A fraction done as thousandths, for an atomic the window reads.
pub(crate) fn thousandths(fraction: f32) -> u32 {
    let clamped = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=1000 above"
    )]
    let value = (clamped * 1000.0).round() as u32;
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_clamped() {
        assert_eq!(thousandths(0.5), 500);
        assert_eq!(thousandths(-1.0), 0);
        assert_eq!(thousandths(7.0), 1000);
        assert_eq!(thousandths(f32::NAN), 0);
    }
}
