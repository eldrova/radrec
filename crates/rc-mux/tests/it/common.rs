//! Paths and ffmpeg/ffprobe runners for the integration tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DEFAULT_FFMPEG_DIR: &str = r"C:\Users\Home\AppData\Local\Microsoft\WinGet\Packages\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe\ffmpeg-9.1-full_build\bin";

pub fn out_dir(sub: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("out")
        .join("rc-mux")
        .join(sub);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn tool(name: &str) -> Option<PathBuf> {
    let dir = std::env::var_os("RC_FFMPEG_DIR")
        .map_or_else(|| PathBuf::from(DEFAULT_FFMPEG_DIR), PathBuf::from);
    let path = dir.join(format!("{name}.exe"));
    path.exists().then_some(path)
}

/// Returns early from a test when ffmpeg is not installed.
macro_rules! require_ffmpeg {
    () => {
        if $crate::common::tool("ffmpeg").is_none() || $crate::common::tool("ffprobe").is_none() {
            eprintln!("ffmpeg/ffprobe not found; skipping (set RC_FFMPEG_DIR)");
            return;
        }
    };
}
pub(crate) use require_ffmpeg;

pub fn run(name: &str, args: &[&str]) -> Output {
    let exe = tool(name).unwrap();
    Command::new(exe).args(args).output().unwrap()
}

/// Runs ffmpeg and asserts success.
pub fn ffmpeg(args: &[&str]) -> Output {
    let out = run("ffmpeg", args);
    assert!(
        out.status.success(),
        "ffmpeg {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Everything ffprobe prints at warning level or above while opening the
/// file and reading every packet.
pub fn ffprobe_warnings(path: &Path) -> String {
    let out = run(
        "ffprobe",
        &[
            "-v",
            "warning",
            "-hide_banner",
            "-show_packets",
            "-of",
            "csv",
            p(path),
        ],
    );
    let mut s = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        s.push_str("(ffprobe failed)");
    }
    s
}

#[derive(Debug, Default)]
pub struct Probe {
    pub streams: Vec<HashMap<String, String>>,
    pub format: HashMap<String, String>,
}

impl Probe {
    pub fn stream(&self, codec_type: &str) -> &HashMap<String, String> {
        self.streams
            .iter()
            .find(|s| s.get("codec_type").map(String::as_str) == Some(codec_type))
            .unwrap_or_else(|| unreachable!("no {codec_type} stream"))
    }
}

pub fn probe(path: &Path) -> Probe {
    let out = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-count_frames",
            "-show_streams",
            "-show_format",
            "-of",
            "default",
            p(path),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let mut probe = Probe::default();
    let mut current: Option<HashMap<String, String>> = None;
    for line in text.lines() {
        match line.trim() {
            "[STREAM]" | "[FORMAT]" => current = Some(HashMap::new()),
            "[/STREAM]" => probe.streams.push(current.take().unwrap()),
            "[/FORMAT]" => probe.format = current.take().unwrap(),
            l => {
                if let (Some(map), Some((k, v))) = (current.as_mut(), l.split_once('=')) {
                    map.insert(k.to_owned(), v.to_owned());
                }
            }
        }
    }
    probe
}

pub fn get<'a>(map: &'a HashMap<String, String>, key: &str) -> &'a str {
    map.get(key).map_or("<missing>", String::as_str)
}

pub fn getf(map: &HashMap<String, String>, key: &str) -> f64 {
    get(map, key).parse().unwrap()
}

/// Decodes every stream fully; returns what ffmpeg printed at error level.
pub fn decode_errors(path: &Path, input_args: &[&str]) -> String {
    let mut args = vec!["-v", "error", "-hide_banner"];
    args.extend_from_slice(input_args);
    args.extend_from_slice(&["-i", p(path), "-f", "null", "-"]);
    let out = run("ffmpeg", &args);
    let mut s = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        s.push_str("(ffmpeg failed)");
    }
    s
}

/// Decodes the video and returns the luma plane of each frame, unscaled
/// (decoding to `gray` would expand limited range).
pub fn decode_luma(path: &Path, input_args: &[&str], width: usize, height: usize) -> Vec<Vec<u8>> {
    let mut args = vec!["-v", "error"];
    args.extend_from_slice(input_args);
    args.extend_from_slice(&[
        "-i",
        p(path),
        "-an",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-",
    ]);
    let out = ffmpeg(&args);
    out.stdout
        .chunks_exact(width * height * 3 / 2)
        .map(|f| f[..width * height].to_vec())
        .collect()
}

/// Decodes the audio to mono 16-bit samples at 48 kHz.
pub fn decode_pcm(path: &Path) -> Vec<i16> {
    let out = ffmpeg(&[
        "-v",
        "error",
        "-i",
        p(path),
        "-vn",
        "-ac",
        "1",
        "-ar",
        "48000",
        "-f",
        "s16le",
        "-",
    ]);
    out.stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}
