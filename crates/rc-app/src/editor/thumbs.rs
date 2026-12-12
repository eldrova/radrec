//! The timeline's thumbnail strip: a few key frames spread over the file, decoded small on a
//! background thread that ends when they are done (or when the file is closed).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use eframe::egui;

use super::media::Picture;
use super::mf::{Gpu, MfThread, VideoReader};
use super::model::Frames;

/// How many thumbnails the strip has.
pub const COUNT: usize = 12;
/// Decoded size of one thumbnail (16:9).
const SIZE: [u32; 2] = [192, 108];

#[derive(Debug, Default)]
struct Shared {
    done: Mutex<Vec<Picture>>,
    stop: AtomicBool,
}

/// The thumbnails decoded so far. Dropping it stops the thread.
#[derive(Debug)]
pub struct Thumbs {
    shared: Arc<Shared>,
}

impl Thumbs {
    pub fn start(path: &std::path::Path, frames: &Arc<Frames>, ctx: &egui::Context) -> Self {
        let (path, frames, ctx) = (path.to_owned(), Arc::clone(frames), ctx.clone());
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("rc-editor-thumbs".into())
            .spawn(move || {
                if let Err(e) = decode(&path, &frames, &ctx, &worker) {
                    tracing::warn!(error = format!("{e:#}"), "thumbnails failed");
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "thumbnail thread not started");
        }
        Self { shared }
    }

    /// Thumbnails finished since the last call, with their slot in [`Picture::frame`].
    pub fn take(&self) -> Vec<Picture> {
        std::mem::take(
            &mut *self
                .shared
                .done
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

impl Drop for Thumbs {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
    }
}

/// The key frame shown in slot `slot`: the one at or before the middle of the slot.
pub fn slot_frame(frames: &Frames, slot: usize) -> usize {
    let total = frames.duration().as_nanos();
    let slots = u128::try_from(COUNT).unwrap_or(1);
    let middle = total * (u128::try_from(slot).unwrap_or(0) * 2 + 1) / (slots * 2);
    let t = Duration::from_nanos(u64::try_from(middle).unwrap_or(u64::MAX));
    frames.key_at_or_before(frames.frame_at(t))
}

fn decode(
    path: &std::path::Path,
    frames: &Frames,
    ctx: &egui::Context,
    shared: &Shared,
) -> anyhow::Result<()> {
    let begin = std::time::Instant::now();
    let _mf = MfThread::start()?;
    let gpu = Gpu::new().ok();
    let [w, h] = SIZE;
    let mut reader = VideoReader::open(path, gpu.as_ref(), w, h)?;
    for slot in 0..COUNT {
        if shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        reader.seek(frames.start(slot_frame(frames, slot)))?;
        let Some((_, sample)) = reader.next()? else {
            break;
        };
        let mut pixels = Vec::new();
        reader.copy(&sample, &mut pixels)?;
        shared
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Picture {
                frame: slot,
                size: reader.size(),
                pixels,
            });
        tracing::debug!(slot, elapsed = ?begin.elapsed(), "thumbnail decoded");
        ctx.request_repaint();
    }
    tracing::info!(elapsed = ?begin.elapsed(), "thumbnails done");
    drop(reader);
    Ok(())
}
