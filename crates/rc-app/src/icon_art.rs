//! Icon artwork drawn in code. Pure functions, shared with `build.rs` (which uses them to make the
//! executable's `.ico`).
//!
//! Each icon has a dark outer edge and a light ring so it stays legible at 16 px on both light and
//! dark taskbars. The three states differ in shape, not only colour:
//! running = ring with a small dot, recording = large solid red disc, error = amber disc with `!`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Running,
    Recording,
    Error,
}

#[derive(Clone, Copy)]
enum Shape {
    /// Centre x, centre y, radius; unit square coordinates.
    Disc(f32, f32, f32),
    /// Left, top, right, bottom.
    Rect(f32, f32, f32, f32),
}

impl Shape {
    fn contains(self, x: f32, y: f32) -> bool {
        match self {
            Self::Disc(cx, cy, r) => (x - cx).powi(2) + (y - cy).powi(2) <= r * r,
            Self::Rect(l, t, r, b) => x >= l && x <= r && y >= t && y <= b,
        }
    }
}

const DARK: [u8; 3] = [0x1A, 0x1A, 0x1A];
const LIGHT: [u8; 3] = [0xF2, 0xF2, 0xF2];
const GREEN: [u8; 3] = [0x3D, 0xDC, 0x84];
const RED: [u8; 3] = [0xE5, 0x30, 0x2A];
const AMBER: [u8; 3] = [0xFF, 0xB0, 0x20];

fn layers(kind: IconKind) -> Vec<(Shape, [u8; 3])> {
    let outline = (Shape::Disc(0.5, 0.5, 0.48), DARK);
    match kind {
        IconKind::Running => vec![
            outline,
            (Shape::Disc(0.5, 0.5, 0.415), LIGHT),
            (Shape::Disc(0.5, 0.5, 0.27), DARK),
            (Shape::Disc(0.5, 0.5, 0.14), GREEN),
        ],
        IconKind::Recording => vec![
            outline,
            (Shape::Disc(0.5, 0.5, 0.415), LIGHT),
            (Shape::Disc(0.5, 0.5, 0.335), RED),
        ],
        IconKind::Error => vec![
            outline,
            (Shape::Disc(0.5, 0.5, 0.415), AMBER),
            (Shape::Rect(0.435, 0.2, 0.565, 0.6), DARK),
            (Shape::Disc(0.5, 0.75, 0.075), DARK),
        ],
    }
}

/// Renders the icon as straight-alpha RGBA, `size * size * 4` bytes, top row first.
pub fn render_rgba(kind: IconKind, size: u32) -> Vec<u8> {
    const SS: u32 = 4; // 4x4 supersampling
    let shapes = layers(kind);
    let mut out = Vec::with_capacity(usize::try_from(size * size * 4).unwrap_or(0));
    let scale = 1.0 / small_f32(size * SS);
    for py in 0..size {
        for px in 0..size {
            // Accumulate premultiplied colour over the subsamples, painting layers in order.
            let mut acc = [0.0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (small_f32(px * SS + sx) + 0.5) * scale;
                    let y = (small_f32(py * SS + sy) + 0.5) * scale;
                    if let Some(rgb) = shapes
                        .iter()
                        .rev()
                        .find(|(s, _)| s.contains(x, y))
                        .map(|(_, c)| c)
                    {
                        for (a, c) in acc.iter_mut().zip(rgb) {
                            *a += f32::from(*c);
                        }
                        acc[3] += 255.0;
                    }
                }
            }
            let n = small_f32(SS * SS);
            let alpha = acc[3] / n;
            for c in &acc[..3] {
                let straight = if alpha > 0.0 {
                    c / n * 255.0 / alpha
                } else {
                    0.0
                };
                out.push(to_u8(straight));
            }
            out.push(to_u8(alpha));
        }
    }
    out
}

fn small_f32(v: u32) -> f32 {
    // Icon coordinates are at most a few thousand, exactly representable in f32.
    #[expect(clippy::cast_precision_loss, reason = "values are < 2^24")]
    let f = v as f32;
    f
}

fn to_u8(v: f32) -> u8 {
    // Clamped to 0..=255 and rounded first, so the conversion cannot truncate meaningfully.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "value is clamped to 0..=255"
    )]
    let b = v.round().clamp(0.0, 255.0) as u8;
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(buf: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = usize::try_from((y * size + x) * 4).unwrap();
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn sizes_and_transparent_corners() {
        for kind in [IconKind::Running, IconKind::Recording, IconKind::Error] {
            for size in [16, 20, 24, 32, 48, 256] {
                let buf = render_rgba(kind, size);
                assert_eq!(buf.len(), usize::try_from(size * size * 4).unwrap());
                assert_eq!(px(&buf, size, 0, 0)[3], 0, "corner must be transparent");
                assert_eq!(
                    px(&buf, size, size / 2, size / 2)[3],
                    255,
                    "centre must be opaque"
                );
            }
        }
    }

    #[test]
    fn states_are_distinct_at_16px() {
        let r = render_rgba(IconKind::Running, 16);
        let c = render_rgba(IconKind::Recording, 16);
        let e = render_rgba(IconKind::Error, 16);
        assert_ne!(r, c);
        assert_ne!(c, e);
        // Recording centre is red, running centre is green.
        assert!(px(&c, 16, 8, 8)[0] > 200 && px(&c, 16, 8, 8)[1] < 80);
        assert!(px(&r, 16, 8, 8)[1] > 180);
    }
}
