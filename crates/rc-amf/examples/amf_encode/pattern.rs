//! The built-in test pattern: a detailed textured background that pans, a
//! few textured objects that move across it, a strip of temporal noise and
//! a static high-contrast "HUD". It is meant to load the encoder the way
//! camera movement over a detailed game scene does, not to look like one.
//!
//! All arithmetic is wrapping 8-bit or bounded by construction; the pattern
//! is deterministic, so two runs encode identical input.

/// Width and height of the tileable background, in luma samples.
const WORLD_W: usize = 4096;
const WORLD_H: usize = 2048;

/// Background pan per frame, in luma samples (even, so chroma stays aligned).
const PAN_X: usize = 6;
const PAN_Y: usize = 2;

/// A moving rectangle.
struct Object {
    width: usize,
    height: usize,
    /// Path: centre + amplitude * triangle(frame * speed).
    speed_x: usize,
    speed_y: usize,
    luma: u8,
    cb: u8,
    cr: u8,
    stripe: usize,
}

const OBJECTS: [Object; 5] = [
    Object {
        width: 360,
        height: 240,
        speed_x: 7,
        speed_y: 3,
        luma: 200,
        cb: 90,
        cr: 200,
        stripe: 8,
    },
    Object {
        width: 200,
        height: 420,
        speed_x: 4,
        speed_y: 9,
        luma: 60,
        cb: 200,
        cr: 100,
        stripe: 4,
    },
    Object {
        width: 520,
        height: 120,
        speed_x: 11,
        speed_y: 2,
        luma: 150,
        cb: 60,
        cr: 60,
        stripe: 16,
    },
    Object {
        width: 160,
        height: 160,
        speed_x: 15,
        speed_y: 13,
        luma: 230,
        cb: 128,
        cr: 128,
        stripe: 2,
    },
    Object {
        width: 300,
        height: 300,
        speed_x: 2,
        speed_y: 5,
        luma: 100,
        cb: 160,
        cr: 40,
        stripe: 32,
    },
];

/// Generates NV12 frames of the pattern.
pub struct Pattern {
    width: usize,
    height: usize,
    world_y: Vec<u8>,
    world_cb: Vec<u8>,
    world_cr: Vec<u8>,
}

/// Integer hash of a lattice point (a few rounds of multiply-xorshift).
fn hash(x: u32, y: u32, seed: u32) -> u32 {
    let mut h = x
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(y.wrapping_mul(0x85EB_CA77))
        .wrapping_add(seed.wrapping_mul(0xC2B2_AE3D));
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^ (h >> 15)
}

/// Tileable value noise with lattice spacing `period`, in 0..=255.
fn value_noise(x: usize, y: usize, period: usize, tile_w: usize, tile_h: usize, seed: u32) -> u32 {
    let cells_x = u32::try_from(tile_w / period).unwrap_or(1).max(1);
    let cells_y = u32::try_from(tile_h / period).unwrap_or(1).max(1);
    let cell_x = u32::try_from(x / period).unwrap_or(0);
    let cell_y = u32::try_from(y / period).unwrap_or(0);
    let fx = u32::try_from((x % period) * 256 / period).unwrap_or(0);
    let fy = u32::try_from((y % period) * 256 / period).unwrap_or(0);
    let corner =
        |dx: u32, dy: u32| hash((cell_x + dx) % cells_x, (cell_y + dy) % cells_y, seed) & 0xFF;
    let top = corner(0, 0) * (256 - fx) + corner(1, 0) * fx;
    let bottom = corner(0, 1) * (256 - fx) + corner(1, 1) * fx;
    (top * (256 - fy) + bottom * fy) >> 16
}

/// Triangle wave of `t` with the given period, in 0..=amplitude.
fn triangle(t: usize, period: usize, amplitude: usize) -> usize {
    let period = period.max(2);
    let phase = t % period;
    let half = period / 2;
    let rising = if phase < half { phase } else { period - phase };
    rising * amplitude / half.max(1)
}

fn clamp_u8(value: u32) -> u8 {
    u8::try_from(value.min(255)).unwrap_or(u8::MAX)
}

impl Pattern {
    pub fn new(width: usize, height: usize) -> Self {
        let mut world_y = vec![0u8; WORLD_W * WORLD_H];
        for (y, row) in world_y.as_chunks_mut::<WORLD_W>().0.iter_mut().enumerate() {
            for (x, sample) in row.iter_mut().enumerate() {
                // Four octaves: large shapes down to pixel-scale texture.
                let coarse = value_noise(x, y, 512, WORLD_W, WORLD_H, 1);
                let medium = value_noise(x, y, 64, WORLD_W, WORLD_H, 2);
                let fine = value_noise(x, y, 8, WORLD_W, WORLD_H, 3);
                let grain = hash(
                    u32::try_from(x).unwrap_or(0),
                    u32::try_from(y).unwrap_or(0),
                    4,
                ) & 0xFF;
                // Hard edges: a sparse grid of lines, like geometry seams.
                let edge = if x % 256 < 3 || y % 192 < 3 { 60 } else { 0 };
                let value = (coarse * 7 + medium * 5 + fine * 3 + grain) / 16;
                *sample = clamp_u8(16 + value * 200 / 255 + edge);
            }
        }
        let (chroma_w, chroma_h) = (WORLD_W / 2, WORLD_H / 2);
        let mut world_cb = vec![0u8; chroma_w * chroma_h];
        let mut world_cr = vec![0u8; chroma_w * chroma_h];
        for y in 0..chroma_h {
            for x in 0..chroma_w {
                let cb = value_noise(x, y, 128, chroma_w, chroma_h, 5);
                let cr = value_noise(x, y, 128, chroma_w, chroma_h, 6);
                let detail = value_noise(x, y, 16, chroma_w, chroma_h, 7);
                if let Some(sample) = world_cb.get_mut(y * chroma_w + x) {
                    *sample = clamp_u8(64 + (cb * 3 + detail) / 8);
                }
                if let Some(sample) = world_cr.get_mut(y * chroma_w + x) {
                    *sample = clamp_u8(64 + (cr * 3 + detail) / 8);
                }
            }
        }
        Self {
            width,
            height,
            world_y,
            world_cb,
            world_cr,
        }
    }

    /// Bytes in one NV12 frame.
    pub fn frame_len(&self) -> usize {
        self.width * self.height * 3 / 2
    }

    /// Writes frame `index` into `frame` (tightly packed NV12: all luma
    /// rows, then interleaved CbCr rows).
    pub fn render(&self, index: usize, frame: &mut [u8]) {
        let (width, height) = (self.width, self.height);
        let (luma, chroma) = frame.split_at_mut((width * height).min(frame.len()));
        let (pan_x, pan_y) = ((index * PAN_X) % WORLD_W, (index * PAN_Y) % WORLD_H);

        // Background.
        for (y, row) in luma.chunks_exact_mut(width).enumerate() {
            let world_row = (y + pan_y) % WORLD_H * WORLD_W;
            for (x, sample) in row.iter_mut().enumerate() {
                let source = world_row + (x + pan_x) % WORLD_W;
                *sample = self.world_y.get(source).copied().unwrap_or(16);
            }
        }
        let chroma_world_w = WORLD_W / 2;
        for (y, row) in chroma.chunks_exact_mut(width).enumerate() {
            let world_row = (y + pan_y / 2) % (WORLD_H / 2) * chroma_world_w;
            for (x, [cb, cr]) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let source = world_row + (x + pan_x / 2) % chroma_world_w;
                *cb = self.world_cb.get(source).copied().unwrap_or(128);
                *cr = self.world_cr.get(source).copied().unwrap_or(128);
            }
        }

        // A band of temporal noise (particles, foliage): new every frame.
        let band_top = height * 2 / 3;
        let seed = u32::try_from(index).unwrap_or(0).wrapping_add(100);
        for y in band_top..(band_top + 96).min(height) {
            for x in (width / 2)..width {
                if let Some(sample) = luma.get_mut(y * width + x) {
                    let noise = hash(
                        u32::try_from(x).unwrap_or(0),
                        u32::try_from(y).unwrap_or(0),
                        seed,
                    ) & 0x3F;
                    *sample = clamp_u8(u32::from(*sample) * 3 / 4 + noise);
                }
            }
        }

        // Moving objects with striped fill.
        for object in &OBJECTS {
            let left = triangle(
                index * object.speed_x,
                2 * (width - object.width),
                width - object.width,
            ) & !1;
            let top = triangle(
                index * object.speed_y,
                2 * (height - object.height),
                height - object.height,
            ) & !1;
            for y in top..top + object.height {
                for x in left..left + object.width {
                    let stripe =
                        ((x - left) / object.stripe + (y - top) / object.stripe).is_multiple_of(2);
                    let value = if stripe {
                        object.luma
                    } else {
                        object.luma / 2 + 16
                    };
                    if let Some(sample) = luma.get_mut(y * width + x) {
                        *sample = value;
                    }
                }
            }
            for y in top / 2..(top + object.height) / 2 {
                for x in left / 2..(left + object.width) / 2 {
                    if let Some([cb, cr]) = chroma.get_mut(y * width + x * 2..y * width + x * 2 + 2)
                    {
                        *cb = object.cb;
                        *cr = object.cr;
                    }
                }
            }
        }

        // Static HUD: one-pixel checkerboard, bars and a frame counter drawn
        // as binary blocks (sharp, saturated, never moves).
        for y in 32..160.min(height) {
            for x in 32..544.min(width) {
                let value = if x < 288 {
                    if (x + y) % 2 == 0 { 235 } else { 16 }
                } else if (x / 4) % 2 == 0 {
                    235
                } else {
                    16
                };
                if let Some(sample) = luma.get_mut(y * width + x) {
                    *sample = value;
                }
            }
        }
        for bit in 0..16usize {
            let on = (index >> bit) & 1 == 1;
            let left = 32 + bit * 32;
            for y in 176..208.min(height) {
                for x in left..(left + 28).min(width) {
                    if let Some(sample) = luma.get_mut(y * width + x) {
                        *sample = if on { 235 } else { 40 };
                    }
                }
            }
        }
    }
}
