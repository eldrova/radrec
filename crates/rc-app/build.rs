//! Makes the executable's icon from the RadREC logo (`assets/radrec.png`) and the tray icon shown
//! while a recording runs (`assets/radrec-recording.png`: the same logo with a green "live"
//! badge in its bottom right corner), and embeds them as icon resources 1 and 2. Both PNGs are 512 px renders of the `.svg` next to
//! them, which `tools/logo/radrec_logo.py` generates. The version information (the name Windows
//! shows in Task Manager and Startup apps) and the application manifest (per-monitor v2 DPI
//! awareness, common controls v6, UTF-8 code page) are embedded too. Also leaves a 64 px copy of
//! the logo in `OUT_DIR` for the settings window.

use std::error::Error;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

const ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
/// Size of the raw RGBA logo the settings window uses as its window icon.
const WINDOW_ICON_SIZE: u32 = 64;
const PRODUCT: &str = "RadREC";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=assets/radrec.png");
    println!("cargo:rerun-if-changed=assets/radrec-recording.png");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let logo = Logo::read(&manifest_dir.join("assets").join("radrec.png"))?;
    let ico_path = out_dir.join("app.ico");
    std::fs::write(&ico_path, ico_file(&logo)?)?;
    std::fs::write(
        out_dir.join("window_icon.rgba"),
        logo.scaled(WINDOW_ICON_SIZE),
    )?;

    // Only the notification area shows this one, so the small sizes would do; the full set keeps
    // one code path.
    let recording = Logo::read(&manifest_dir.join("assets").join("radrec-recording.png"))?;
    let recording_ico_path = out_dir.join("recording.ico");
    std::fs::write(&recording_ico_path, ico_file(&recording)?)?;

    let manifest = manifest_dir.join("app.manifest");
    // Icon 1 comes first: Windows shows the first icon group of an executable as its icon.
    let rc = format!(
        "1 ICON \"{}\"\n2 ICON \"{}\"\n1 24 \"{}\"\n{}",
        rc_escape(&ico_path.display().to_string()),
        rc_escape(&recording_ico_path.display().to_string()),
        rc_escape(&manifest.display().to_string()),
        version_info(&std::env::var("CARGO_PKG_VERSION")?)?,
    );
    let rc_path = out_dir.join("app.rc");
    std::fs::write(&rc_path, rc)?;
    // The settings window's toolkit (winit/glutin) imports OpenGL and DWM and its hotkey capture
    // uses comctl32's window subclassing; sounds use winmm. Delay-loading keeps these DLLs out
    // of the background process until something calls them.
    for dll in ["OPENGL32.dll", "dwmapi.dll", "winmm.dll", "comctl32.dll"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
    embed_resource::compile(&rc_path, embed_resource::NONE).manifest_required()?;
    Ok(())
}

fn rc_escape(path: &str) -> String {
    path.replace('\\', "\\\\")
}

/// A `VERSIONINFO` resource naming the product. `version` is `MAJOR.MINOR.PATCH`.
fn version_info(version: &str) -> Result<String, Box<dyn Error>> {
    let mut parts = [0u16; 4];
    for (part, text) in parts.iter_mut().zip(version.split('.')) {
        *part = text.parse()?;
    }
    let [a, b, c, d] = parts;
    Ok(format!(
        "1 VERSIONINFO\n\
         FILEVERSION {a},{b},{c},{d}\n\
         PRODUCTVERSION {a},{b},{c},{d}\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         BEGIN\n\
         BLOCK \"StringFileInfo\"\n\
         BEGIN\n\
         BLOCK \"040904B0\"\n\
         BEGIN\n\
         VALUE \"FileDescription\", \"{PRODUCT}\"\n\
         VALUE \"ProductName\", \"{PRODUCT}\"\n\
         VALUE \"InternalName\", \"{PRODUCT}\"\n\
         VALUE \"OriginalFilename\", \"{PRODUCT}.exe\"\n\
         VALUE \"FileVersion\", \"{version}\"\n\
         VALUE \"ProductVersion\", \"{version}\"\n\
         END\n\
         END\n\
         BLOCK \"VarFileInfo\"\n\
         BEGIN\n\
         VALUE \"Translation\", 0x409, 1200\n\
         END\n\
         END\n"
    ))
}

/// The logo as premultiplied RGBA in `f32`, square.
struct Logo {
    side: usize,
    premultiplied: Vec<[f32; 4]>,
}

impl Logo {
    fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
        // ALPHA: a logo that fills its square is saved without an alpha channel.
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info()?;
        let mut buf = vec![0; reader.output_buffer_size().ok_or("logo too large")?];
        let info = reader.next_frame(&mut buf)?;
        if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
            return Err(format!("{} must be 8-bit RGBA", path.display()).into());
        }
        if info.width != info.height {
            return Err(format!("{} must be square", path.display()).into());
        }
        let premultiplied = buf
            .get(..info.buffer_size())
            .ok_or("short logo buffer")?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| {
                let alpha = f32::from(a) / 255.0;
                [
                    f32::from(r) * alpha,
                    f32::from(g) * alpha,
                    f32::from(b) * alpha,
                    f32::from(a),
                ]
            })
            .collect();
        Ok(Self {
            side: usize::try_from(info.width)?,
            premultiplied,
        })
    }

    /// Straight-alpha RGBA, `size * size * 4` bytes, top row first. Each output pixel is the
    /// area-weighted average of the source pixels it covers, in premultiplied alpha so that the
    /// transparent (black) surroundings do not darken the edges.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pixel indexes below 2^16 and channel values clamped to 0..=255"
    )]
    fn scaled(&self, size: u32) -> Vec<u8> {
        let n = size as usize;
        let side = self.side;
        let ratio = side as f64 / n as f64;
        // The source pixels output pixel `i` covers along one axis, with their weights.
        let taps = |i: usize| -> Vec<(usize, f64)> {
            let start = i as f64 * ratio;
            let end = start + ratio;
            (start.floor() as usize..(end.ceil() as usize).min(side))
                .filter_map(|s| {
                    let covered = end.min(s as f64 + 1.0) - start.max(s as f64);
                    (covered > 0.0).then_some((s, covered / ratio))
                })
                .collect()
        };
        let taps: Vec<Vec<(usize, f64)>> = (0..n).map(taps).collect();
        let pixel = |buf: &[[f64; 4]], i: usize| buf.get(i).copied().unwrap_or_default();
        let source: Vec<[f64; 4]> = self
            .premultiplied
            .iter()
            .map(|p| p.map(f64::from))
            .collect();
        // Horizontal pass: `side` rows of `n` pixels.
        let mut narrow = Vec::with_capacity(side * n);
        for y in 0..side {
            for row_taps in &taps {
                let mut acc = [0.0f64; 4];
                for &(sx, w) in row_taps {
                    for (a, c) in acc.iter_mut().zip(pixel(&source, y * side + sx)) {
                        *a += c * w;
                    }
                }
                narrow.push(acc);
            }
        }
        // Vertical pass, then back to straight alpha.
        let mut out = Vec::with_capacity(n * n * 4);
        for column_taps in &taps {
            for x in 0..n {
                let mut acc = [0.0f64; 4];
                for &(sy, w) in column_taps {
                    for (a, c) in acc.iter_mut().zip(pixel(&narrow, sy * n + x)) {
                        *a += c * w;
                    }
                }
                let alpha = acc[3] / 255.0;
                for c in &acc[..3] {
                    let straight = if alpha > 0.0 { c / alpha } else { 0.0 };
                    out.push(straight.round().clamp(0.0, 255.0) as u8);
                }
                out.push(acc[3].round().clamp(0.0, 255.0) as u8);
            }
        }
        out
    }
}

/// Writes a `.ico` with one 32-bit BMP image per size (bottom-up BGRA plus an all-zero AND mask).
fn ico_file(logo: &Logo) -> Result<Vec<u8>, Box<dyn Error>> {
    let images: Vec<(u32, Vec<u8>)> = ICON_SIZES
        .iter()
        .map(|&s| Ok::<_, Box<dyn Error>>((s, bmp_entry(&logo.scaled(s), s)?)))
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&u16::try_from(images.len())?.to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (size, data) in &images {
        let dim = if *size >= 256 {
            0
        } else {
            u8::try_from(*size)?
        };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bit count
        out.extend_from_slice(&u32::try_from(data.len())?.to_le_bytes());
        out.extend_from_slice(&u32::try_from(offset)?.to_le_bytes());
        offset += data.len();
    }
    for (_, data) in images {
        out.extend_from_slice(&data);
    }
    Ok(out)
}

fn bmp_entry(rgba: &[u8], size: u32) -> Result<Vec<u8>, Box<dyn Error>> {
    let row = usize::try_from(size)? * 4;
    let mask_row = usize::try_from(size.div_ceil(32) * 4)?;
    let mut out = Vec::new();
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&i32::try_from(size)?.to_le_bytes());
    out.extend_from_slice(&i32::try_from(size * 2)?.to_le_bytes()); // XOR + AND heights
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]); // compression, sizes, resolution, palette: all zero
    for line in rgba.chunks_exact(row).rev() {
        for &[r, g, b, a] in line.as_chunks::<4>().0 {
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    out.resize(out.len() + mask_row * usize::try_from(size)?, 0);
    Ok(out)
}
