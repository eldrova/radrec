//! Screenshots: the captured picture at the monitor's own resolution, saved as a lossless PNG.
//!
//! ```text
//! controller ──ShotJob──▶ video thread: one GPU copy of the captured frame ([`rc_capture::Snapshot`])
//!                              │
//!                              ▼
//!                  screenshot writer (`rc-shot`, background priority):
//!                  read back → BGRA to RGB → PNG → file ──▶ controller: Done
//! ```
//!
//! The picture is the one the capture already holds for the video, before its conversion to
//! the encoder's format: no second capture, nothing done on the slots that take no screenshot.
//! Everything that costs time (reading the copy back, compressing, writing) happens on this
//! module's own thread in Windows' background mode, so a game always comes first.

use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use rc_capture::{BgraImage, Snapshot};

use super::real::{Msg, Names, tell};
use super::sys;

/// Screenshots that may wait for the writer, the one being written not counted.
pub const QUEUE: usize = 4;
/// How long the writer waits for the GPU to finish the copy before giving up. It normally takes
/// well under a frame.
const COPY_WAIT: Duration = Duration::from_secs(2);
/// How often it looks whether the copy is done.
const COPY_POLL: Duration = Duration::from_millis(2);

/// Where a screenshot goes; decided when the key was pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShotJob {
    pub dir: PathBuf,
    /// File name without extension.
    pub stem: String,
}

/// What the video thread hands the writer: the job and the copy of the picture, or why there
/// is none (a user-facing message).
struct Work {
    job: ShotJob,
    picture: Result<Snapshot, String>,
}

/// The result of one screenshot: the file, or a user-facing message.
#[derive(Debug)]
pub struct Done {
    pub result: Result<PathBuf, String>,
}

/// The way the video thread hands its copies to the writer. Cheap to clone.
#[derive(Clone)]
pub struct ShotSender(SyncSender<Work>);

impl std::fmt::Debug for ShotSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShotSender").finish_non_exhaustive()
    }
}

impl ShotSender {
    /// Queues a picture without waiting. Returns `false` when the writer cannot take it: the
    /// picture is then dropped and the user is told.
    pub fn deliver(&self, job: ShotJob, picture: Result<Snapshot, String>) -> bool {
        match self.0.try_send(Work { job, picture }) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }
}

/// Handle to the screenshot writer thread. The thread ends when every sender is gone.
#[derive(Debug)]
pub struct ScreenshotWriter {
    tx: ShotSender,
}

impl ScreenshotWriter {
    pub fn spawn(results: SyncSender<Msg>, names: Names) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        thread::Builder::new()
            .name("rc-shot".into())
            .spawn(move || run(&rx, &results, &names))?;
        Ok(Self { tx: ShotSender(tx) })
    }

    pub fn sender(&self) -> ShotSender {
        self.tx.clone()
    }
}

fn run(work: &Receiver<Work>, results: &SyncSender<Msg>, names: &Names) {
    sys::background_priority();
    while let Ok(Work { job, picture }) = work.recv() {
        let result = match picture {
            Ok(snapshot) => catch_unwind(AssertUnwindSafe(|| save(&snapshot, &job, names)))
                .unwrap_or_else(|_| Err("Screenshot not saved (details in the log file).".into())),
            Err(message) => Err(message),
        };
        if let Err(message) = &result {
            tracing::warn!(%message, dir = %job.dir.display(), "screenshot not saved");
        }
        tell(results, Msg::ScreenshotDone(Done { result }));
    }
}

/// Nothing of a screenshot stays in memory afterwards: the picture (about 15 MB at 2560x1440)
/// is allocated for it and freed when it is written.
fn save(snapshot: &Snapshot, job: &ShotJob, names: &Names) -> Result<PathBuf, String> {
    let started = Instant::now();
    let image = read_back(snapshot)?;
    let read = started.elapsed();
    let (width, height) = (image.width, image.height);
    let rgb = bgra_to_rgb(image.pixels);
    std::fs::create_dir_all(&job.dir).map_err(|error| {
        tracing::error!(%error, dir = %job.dir.display(), "screenshot folder cannot be created");
        format!(
            "Screenshot not saved: the folder could not be created ({}).",
            job.dir.display()
        )
    })?;
    let path = names.reserve_as(&job.dir, &job.stem, "png");
    let written = write_png(&path, width, height, &rgb);
    names.release(&path);
    let bytes = written.map_err(|error| {
        tracing::error!(error = format!("{error:#}"), path = %path.display(), "screenshot not written");
        format!("Screenshot not saved: the file could not be written ({error}).")
    })?;
    tracing::info!(
        path = %path.display(),
        width,
        height,
        bytes,
        ?read,
        total = ?started.elapsed(),
        "screenshot saved"
    );
    Ok(path)
}

/// Waits, bounded, for the GPU to finish the copy, then reads it.
fn read_back(snapshot: &Snapshot) -> Result<BgraImage, String> {
    let deadline = Instant::now() + COPY_WAIT;
    loop {
        match snapshot.read() {
            Ok(Some(image)) => return Ok(image),
            Ok(None) if Instant::now() < deadline => thread::sleep(COPY_POLL),
            Ok(None) => {
                tracing::error!("the GPU did not finish the screenshot copy in time");
                return Err("Screenshot not saved: the graphics card did not answer.".into());
            }
            Err(error) => {
                tracing::error!(%error, "the screenshot could not be read back");
                return Err(
                    "Screenshot not saved: the picture could not be read from the \
                            graphics card."
                        .into(),
                );
            }
        }
    }
}

/// Packs BGRA pixels into RGB in place, the alpha byte dropped (the desktop is opaque). Pixel
/// `i` is read whole before its RGB is written at `3 * i`, which never reaches past it.
fn bgra_to_rgb(mut pixels: Vec<u8>) -> Vec<u8> {
    let count = pixels.len() / 4;
    for i in 0..count {
        let Some(&[b, g, r, _]) = pixels.get(4 * i..4 * i + 4) else {
            break;
        };
        if let Some(out) = pixels.get_mut(3 * i..3 * i + 3) {
            out.copy_from_slice(&[r, g, b]);
        }
    }
    pixels.truncate(count * 3);
    pixels
}

/// Writes an 8-bit RGB PNG tagged sRGB, to a temporary name first so that a file with the
/// final name is always complete. Returns its size.
fn write_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> anyhow::Result<u64> {
    let part = path.with_extension("png.part");
    let result = (|| -> anyhow::Result<u64> {
        let file = std::fs::File::create(&part)?;
        let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            // fdeflate: a few tens of milliseconds for a 1440p picture, files a little
            // larger than the slow levels give. Time on the processor is what matters here.
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(rgb)?;
            writer.finish()?;
        }
        out.flush()?;
        let file = out.into_inner().map_err(|error| error.into_error())?;
        let bytes = file.metadata()?.len();
        drop(file);
        std::fs::rename(&part, path)?;
        Ok(bytes)
    })();
    if result.is_err()
        && let Err(error) = std::fs::remove_file(&part)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, part = %part.display(), "a half-written screenshot was left behind");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_becomes_rgb() {
        let pixels = vec![1, 2, 3, 255, 10, 20, 30, 0, 7, 8, 9, 1];
        assert_eq!(bgra_to_rgb(pixels), [3, 2, 1, 30, 20, 10, 9, 8, 7]);
    }

    #[test]
    fn a_png_is_written_under_its_final_name_only_when_complete() {
        let dir = std::env::temp_dir().join(format!("rc-shot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.png");
        let (width, height) = (64_u32, 32_u32);
        let rgb: Vec<u8> = (0..width * height * 3).map(|i| (i % 251) as u8).collect();
        let bytes = write_png(&path, width, height, &rgb).unwrap();
        assert_eq!(bytes, std::fs::metadata(&path).unwrap().len());
        assert!(!path.with_extension("png.part").exists());

        let decoder =
            png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut back = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut back).unwrap();
        assert_eq!((info.width, info.height), (width, height));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(&back[..info.buffer_size()], &rgb[..]);

        // A folder in the way: nothing is left behind.
        let blocked = dir.join("b.png");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(write_png(&blocked, width, height, &rgb).is_err());
        assert!(!blocked.with_extension("png.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
