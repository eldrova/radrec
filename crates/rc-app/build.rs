//! Generates the executable's icon from the shared artwork and embeds it together with the
//! application manifest (per-monitor v2 DPI awareness, common controls v6, UTF-8 code page).

use std::error::Error;
use std::path::PathBuf;

#[expect(
    dead_code,
    reason = "build script only draws the application icon, not every state"
)]
#[path = "src/icon_art.rs"]
mod icon_art;

const ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=src/icon_art.rs");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let ico_path = out_dir.join("app.ico");
    std::fs::write(&ico_path, ico_file(icon_art::IconKind::Running)?)?;

    let manifest = manifest_dir.join("app.manifest");
    let rc = format!(
        "1 ICON \"{}\"\n1 24 \"{}\"\n",
        rc_escape(&ico_path.display().to_string()),
        rc_escape(&manifest.display().to_string()),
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

/// Writes a `.ico` with one 32-bit BMP image per size (bottom-up BGRA plus an all-zero AND mask).
fn ico_file(kind: icon_art::IconKind) -> Result<Vec<u8>, Box<dyn Error>> {
    let images: Vec<(u32, Vec<u8>)> = ICON_SIZES
        .iter()
        .map(|&s| Ok::<_, Box<dyn Error>>((s, bmp_entry(&icon_art::render_rgba(kind, s), s)?)))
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
