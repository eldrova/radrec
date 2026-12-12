//! Captures the monitor for a few seconds and writes every 60 fps slot as raw NV12: the
//! encoder's exact input, uncompressed. `tools/quality/rc_quality.py refcheck` uses it to
//! measure how much the encoded reference of a quality measurement loses.
//!
//! ```text
//! nv12_dump --out FILE.nv12 [--seconds N]
//! ```
//!
//! About 5.5 MB per frame, 330 MB per second, all of it held in memory until the capture
//! is over and written to disk afterwards, so the disk does not slow the capture down:
//! keep it to a few seconds. Every slot is read back from the GPU, which nothing in the
//! real pipeline does; a readback that takes longer than a slot makes the capture skip
//! ahead, and the summary line counts the slots that were repeats.
//!
//! Captures the monitor `RC_CAPTURE_MONITOR` names, like every diagnostics tool.

use std::error::Error;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rc_capture::{
    CaptureConfig, CursorCapture, GraphicsDevice, MonitorCapture, epoch_now, read_nv12,
};
use rc_core::OutputFormat;

fn main() -> Result<(), Box<dyn Error>> {
    let mut out: Option<PathBuf> = None;
    let mut seconds = 5_u32;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(value()?)),
            "--seconds" => seconds = value()?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let out = out.ok_or("--out FILE.nv12 is required")?;
    if !(1..=30).contains(&seconds) {
        return Err("--seconds must be 1..=30 (330 MB of memory per second)".into());
    }

    let format = OutputFormat::QHD_60;
    let frames = usize::try_from(seconds * format.fps)?;
    let frame_len = usize::try_from(format.width * format.height * 3 / 2)?;
    let mut data: Vec<u8> = Vec::with_capacity(frames * frame_len);

    let graphics = GraphicsDevice::new()?;
    let config = CaptureConfig::new(format, CursorCapture::Shown);
    let mut capture = MonitorCapture::start(&graphics, config, epoch_now())?;
    let mut repeated = 0_u32;
    let mut slowest = Duration::ZERO;
    for _ in 0..frames {
        let frame = capture.next_frame()?;
        repeated += u32::from(frame.repeated);
        let reading = Instant::now();
        let picture = read_nv12(&graphics, &frame.texture)?;
        slowest = slowest.max(reading.elapsed());
        data.extend_from_slice(&picture.y);
        data.extend_from_slice(&picture.uv);
    }
    let stats = capture.stats();
    drop(capture);

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(&out)?;
    file.write_all(&data)?;
    println!(
        "nv12_dump frames={frames} repeated={repeated} caught_up={} slowest_readback_ms={:.1} \
         size={}x{} bytes={} path={}",
        stats.caught_up,
        slowest.as_secs_f64() * 1000.0,
        format.width,
        format.height,
        data.len(),
        out.display()
    );
    Ok(())
}
