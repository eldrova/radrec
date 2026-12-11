//! Writes NV12 pictures as 24-bit BMP files for inspection.

use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use rc_capture::Nv12Image;

/// A rectangle of the picture, in luma pixels.
#[derive(Debug, Clone, Copy)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=255 before the cast"
)]
fn to_byte(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// BT.709 limited-range Y'CbCr to full-range B, G, R.
fn to_bgr(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = (f32::from(y) - 16.0) * (255.0 / 219.0);
    let cb = (f32::from(cb) - 128.0) * (255.0 / 224.0);
    let cr = (f32::from(cr) - 128.0) * (255.0 / 224.0);
    let r = y + 1.5748 * cr;
    let b = y + 1.8556 * cb;
    let g = (y - 0.2126 * r - 0.0722 * b) / 0.7152;
    [to_byte(b), to_byte(g), to_byte(r)]
}

/// Writes `image` (or the part of it inside `crop`) to `path`.
pub fn write_bmp(path: &Path, image: &Nv12Image, crop: Option<Crop>) -> Result<(), Box<dyn Error>> {
    let crop = crop.unwrap_or(Crop {
        x: 0,
        y: 0,
        width: image.width,
        height: image.height,
    });
    let x0 = crop.x.min(image.width);
    let y0 = crop.y.min(image.height);
    let width = crop.width.min(image.width - x0);
    let height = crop.height.min(image.height - y0);
    if width == 0 || height == 0 {
        return Err("the crop rectangle is outside the picture".into());
    }
    let row_bytes = (width * 3).next_multiple_of(4);
    let pixel_bytes = row_bytes * height;
    let mut out = BufWriter::new(File::create(path)?);
    // BITMAPFILEHEADER
    out.write_all(b"BM")?;
    out.write_all(&(54 + pixel_bytes).to_le_bytes())?;
    out.write_all(&0_u32.to_le_bytes())?;
    out.write_all(&54_u32.to_le_bytes())?;
    // BITMAPINFOHEADER, bottom-up
    out.write_all(&40_u32.to_le_bytes())?;
    out.write_all(&width.to_le_bytes())?;
    out.write_all(&height.to_le_bytes())?;
    out.write_all(&1_u16.to_le_bytes())?;
    out.write_all(&24_u16.to_le_bytes())?;
    out.write_all(&0_u32.to_le_bytes())?;
    out.write_all(&pixel_bytes.to_le_bytes())?;
    out.write_all(&[0; 16])?;

    let stride = image.width as usize;
    let padding = vec![0_u8; (row_bytes - width * 3) as usize];
    for y in (y0..y0 + height).rev() {
        let luma_row = y as usize * stride;
        let chroma_row = (y / 2) as usize * stride;
        for x in x0..x0 + width {
            let luma = image.y.get(luma_row + x as usize).copied().unwrap_or(16);
            let chroma_at = chroma_row + (x as usize / 2) * 2;
            let cb = image.uv.get(chroma_at).copied().unwrap_or(128);
            let cr = image.uv.get(chroma_at + 1).copied().unwrap_or(128);
            out.write_all(&to_bgr(luma, cb, cr))?;
        }
        out.write_all(&padding)?;
    }
    out.flush()?;
    Ok(())
}
