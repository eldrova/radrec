//! Converter correctness on the real GPU, against a CPU reference of the
//! BT.709 limited-range math. No screen capture involved: known BGRA
//! pictures go through the same `Converter::convert` the capture path uses.
//!
//! Run with `cargo test -p rc-capture -- --nocapture` to see the error
//! figures for each pattern.

#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "test pictures and the f64 reference are built from small, range-checked numbers"
)]

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_RASTERIZER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_IMMUTABLE,
    D3D11_VIEWPORT, ID3D11RasterizerState, ID3D11ShaderResourceView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};

use super::*;
use crate::pool::{SharedTexture, TexturePool};
use crate::readback::{Nv12Image, read_nv12};

const OUT_W: u32 = 2560;
const OUT_H: u32 = 1440;

/// A BGRA8 picture in system memory.
struct Picture {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl Picture {
    fn from_fn(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Self {
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let [r, g, b] = pixel(x, y);
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
        }
        Self {
            width,
            height,
            bgra,
        }
    }

    /// RGB at a position, clamped to the edges like the sampler does.
    fn rgb(&self, x: i64, y: i64) -> [f64; 3] {
        let x = x.clamp(0, i64::from(self.width) - 1) as usize;
        let y = y.clamp(0, i64::from(self.height) - 1) as usize;
        let at = (y * self.width as usize + x) * 4;
        [
            f64::from(self.bgra[at + 2]),
            f64::from(self.bgra[at + 1]),
            f64::from(self.bgra[at]),
        ]
    }

    /// Bilinear sample at a position in pixel-corner coordinates (the centre
    /// of pixel 0 is 0.5), clamped, in f64.
    fn bilinear(&self, x: f64, y: f64) -> [f64; 3] {
        let (fx, fy) = (x - 0.5, y - 0.5);
        let (x0, y0) = (fx.floor(), fy.floor());
        let (tx, ty) = (fx - x0, fy - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let mut out = [0.0; 3];
        for (dy, wy) in [(0, 1.0 - ty), (1, ty)] {
            for (dx, wx) in [(0, 1.0 - tx), (1, tx)] {
                let texel = self.rgb(x0 + dx, y0 + dy);
                for (acc, value) in out.iter_mut().zip(texel) {
                    *acc += value * wx * wy;
                }
            }
        }
        out
    }
}

// The reference: BT.709 (Kr = 0.2126, Kb = 0.0722), 8-bit studio range.
fn ref_luma([r, g, b]: [f64; 3]) -> f64 {
    16.0 + 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0
}

fn ref_chroma([r, g, b]: [f64; 3]) -> [f64; 2] {
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        128.0 + 224.0 * ((b - y) / 1.8556) / 255.0,
        128.0 + 224.0 * ((r - y) / 1.5748) / 255.0,
    ]
}

/// What the output should be, as real numbers before rounding to 8 bits.
struct Reference {
    y: Vec<f64>,
    uv: Vec<f64>,
}

/// Reference for a picture occupying `rect` of the output: bilinear scaling
/// (an identity for 1:1) followed by left-sited 4:2:0 with a [1 2 1]/4
/// horizontal, [1 1]/2 vertical chroma filter. Outside `rect` is black.
fn reference(picture: &Picture, rect: PictureRect) -> Reference {
    let sx = f64::from(picture.width) / f64::from(rect.width);
    let sy = f64::from(picture.height) / f64::from(rect.height);
    let inside = |x: u32, y: u32| {
        x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
    };
    // Source position of an output position given in luma pixel-corner
    // coordinates.
    let map = |x: f64, y: f64| ((x - f64::from(rect.x)) * sx, (y - f64::from(rect.y)) * sy);

    let mut y_plane = Vec::with_capacity((OUT_W * OUT_H) as usize);
    for y in 0..OUT_H {
        for x in 0..OUT_W {
            y_plane.push(if inside(x, y) {
                let (u, v) = map(f64::from(x) + 0.5, f64::from(y) + 0.5);
                ref_luma(picture.bilinear(u, v))
            } else {
                16.0
            });
        }
    }
    let mut uv_plane = Vec::with_capacity((OUT_W * OUT_H / 2) as usize);
    for j in 0..OUT_H / 2 {
        for i in 0..OUT_W / 2 {
            if inside(2 * i, 2 * j) {
                // Chroma site: centre of luma column 2i, between rows 2j and
                // 2j+1. Two taps half a luma pixel to either side.
                let site_x = f64::from(2 * i) + 0.5;
                let site_y = f64::from(2 * j) + 1.0;
                let (u0, v0) = map(site_x - 0.5, site_y);
                let (u1, v1) = map(site_x + 0.5, site_y);
                let a = picture.bilinear(u0, v0);
                let b = picture.bilinear(u1, v1);
                let rgb = [
                    (a[0] + b[0]) / 2.0,
                    (a[1] + b[1]) / 2.0,
                    (a[2] + b[2]) / 2.0,
                ];
                uv_plane.extend_from_slice(&ref_chroma(rgb));
            } else {
                uv_plane.extend_from_slice(&[128.0, 128.0]);
            }
        }
    }
    Reference {
        y: y_plane,
        uv: uv_plane,
    }
}

#[derive(Debug, Clone, Copy)]
struct PlaneError {
    /// Largest |gpu - round(reference)| in code values.
    max: u32,
    /// Mean |gpu - round(reference)|.
    mean: f64,
    /// Largest |gpu - reference| against the unrounded reference: 0.5 is a
    /// perfect rounding.
    max_real: f64,
    /// Samples that differ from the rounded reference.
    mismatched: usize,
    samples: usize,
}

fn compare(gpu: &[u8], reference: &[f64]) -> PlaneError {
    assert_eq!(gpu.len(), reference.len());
    let mut error = PlaneError {
        max: 0,
        mean: 0.0,
        max_real: 0.0,
        mismatched: 0,
        samples: gpu.len(),
    };
    let mut sum = 0_u64;
    for (&got, &want) in gpu.iter().zip(reference) {
        let rounded = want.round().clamp(0.0, 255.0) as i32;
        let diff = (i32::from(got) - rounded).unsigned_abs();
        error.max = error.max.max(diff);
        error.mismatched += usize::from(diff != 0);
        sum += u64::from(diff);
        error.max_real = error.max_real.max((f64::from(got) - want).abs());
    }
    error.mean = sum as f64 / gpu.len() as f64;
    error
}

struct Rig {
    graphics: GraphicsDevice,
    converter: Converter,
    pool: TexturePool,
}

impl Rig {
    fn new() -> Self {
        let graphics = GraphicsDevice::new().expect("D3D11 device on the primary adapter");
        let converter = Converter::new(&graphics, OUT_W, OUT_H, GpuTiming::Off).unwrap();
        let pool = TexturePool::new(graphics.device(), OUT_W, OUT_H, 1, 8).unwrap();
        Self {
            graphics,
            converter,
            pool,
        }
    }

    fn convert(&mut self, picture: &Picture) -> (SharedTexture, Nv12Image) {
        let view = upload(&self.graphics, picture);
        let target = self.pool.acquire().unwrap().expect("a free output texture");
        self.converter
            .convert(&view, picture.width, picture.height, target.slot())
            .unwrap();
        let image = read_nv12(&self.graphics, &target).unwrap();
        (target, image)
    }

    /// Converts and compares with the reference; returns (luma, chroma).
    fn check(&mut self, name: &str, picture: &Picture) -> (PlaneError, PlaneError) {
        let rect = fit(picture.width, picture.height, OUT_W, OUT_H);
        let (_, image) = self.convert(picture);
        let want = reference(picture, rect);
        let luma = compare(&image.y, &want.y);
        let chroma = compare(&image.uv, &want.uv);
        for (plane, error) in [("Y ", luma), ("UV", chroma)] {
            println!(
                "{name:<28} {plane}: max {} | mean {:.6} | max vs real {:.4} | mismatched {} of {}",
                error.max, error.mean, error.max_real, error.mismatched, error.samples
            );
        }
        (luma, chroma)
    }
}

/// Uploads a picture as an immutable BGRA8 texture and returns its view.
fn upload(graphics: &GraphicsDevice, picture: &Picture) -> [Option<ID3D11ShaderResourceView>; 1] {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: picture.width,
        Height: picture.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0.cast_unsigned(),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: picture.bgra.as_ptr().cast(),
        SysMemPitch: picture.width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    let mut view = None;
    // SAFETY: the descriptor, the initial data (width * height * 4 bytes,
    // alive for the call) and the out-pointers are valid.
    unsafe {
        let device = graphics.device();
        device
            .CreateTexture2D(
                &raw const desc,
                Some(&raw const data),
                Some(&raw mut texture),
            )
            .unwrap();
        device
            .CreateShaderResourceView(texture.as_ref().unwrap(), None, Some(&raw mut view))
            .unwrap();
    }
    [view]
}

/// 100 % and 75 % colour bars over a grey staircase.
fn colour_bars() -> Picture {
    const BARS: [[u8; 3]; 8] = [
        [255, 255, 255],
        [255, 255, 0],
        [0, 255, 255],
        [0, 255, 0],
        [255, 0, 255],
        [255, 0, 0],
        [0, 0, 255],
        [0, 0, 0],
    ];
    Picture::from_fn(OUT_W, OUT_H, |x, y| {
        let bar = BARS[(x * 8 / OUT_W) as usize];
        if y < OUT_H / 2 {
            bar
        } else if y < OUT_H * 3 / 4 {
            bar.map(|c| (u32::from(c) * 3 / 4) as u8)
        } else {
            let step = (x * 32 / OUT_W * 255 / 31) as u8;
            [step, step, step]
        }
    })
}

/// Horizontal ramps of grey and of each primary, with a slow vertical ramp
/// in the other channels so the whole range of every coefficient is hit.
fn ramps() -> Picture {
    Picture::from_fn(OUT_W, OUT_H, |x, y| {
        let h = (x * 256 / OUT_W) as u8;
        let v = (y * 256 / OUT_H) as u8;
        match y * 6 / OUT_H {
            0 => [h, h, h],
            1 => [h, v, 0],
            2 => [0, h, v],
            3 => [v, 0, h],
            4 => [h, 255 - h, v],
            _ => [255 - h, v, h],
        }
    })
}

/// The cases 4:2:0 is worst at: single-pixel columns, rows and checkerboards
/// of saturated complementary colours.
fn fine_chroma() -> Picture {
    const RED: [u8; 3] = [255, 0, 0];
    const CYAN: [u8; 3] = [0, 255, 255];
    const GREEN: [u8; 3] = [0, 255, 0];
    const MAGENTA: [u8; 3] = [255, 0, 255];
    const BLUE: [u8; 3] = [0, 0, 255];
    const YELLOW: [u8; 3] = [255, 255, 0];
    Picture::from_fn(OUT_W, OUT_H, |x, y| match (x * 4 / OUT_W, y * 3 / OUT_H) {
        (0, 0) => [RED, CYAN][(x % 2) as usize],
        (1, 0) => [GREEN, MAGENTA][(y % 2) as usize],
        (2, 0) => [BLUE, YELLOW][((x + y) % 2) as usize],
        (3, 0) => [RED, GREEN, BLUE][(x % 3) as usize],
        (0, 1) => [RED, CYAN][((x / 2) % 2) as usize],
        (1, 1) => [GREEN, MAGENTA][(x.div_ceil(2) % 2) as usize],
        (2, 1) => [BLUE, YELLOW][((y / 2 + x) % 2) as usize],
        (3, 1) => {
            if x % 7 == 0 || y % 5 == 0 {
                MAGENTA
            } else {
                [16, 16, 16]
            }
        }
        // Text-like: one-pixel coloured strokes on white.
        _ => {
            if (x / 3 + y / 5) % 4 == 0 && x % 3 == 0 {
                [(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]
            } else {
                [255, 255, 255]
            }
        }
    })
}

/// Uncorrelated pixels: every chroma sample mixes six unrelated colours.
fn noise() -> Picture {
    Picture::from_fn(OUT_W, OUT_H, |x, y| {
        let mut state = (y * OUT_W + x).wrapping_mul(0x9E37_79B9) ^ 0x85EB_CA6B;
        state ^= state >> 15;
        state = state.wrapping_mul(0x2C1B_3C6D);
        state ^= state >> 12;
        state = state.wrapping_mul(0x297A_2D39);
        state ^= state >> 15;
        [state as u8, (state >> 8) as u8, (state >> 16) as u8]
    })
}

/// Asserts a 1:1 conversion is as good as 8-bit rounding allows.
fn assert_tight((luma, chroma): (PlaneError, PlaneError)) {
    for error in [luma, chroma] {
        assert!(error.max <= 1, "{error:?}");
        // The GPU works in f32 and rounds once; it may land on the other
        // side of a rounding boundary, never further away than that.
        assert!(error.max_real <= 0.5 + 0.01, "{error:?}");
        assert!(error.mean <= 0.01, "{error:?}");
    }
}

#[test]
fn colour_bars_match_reference() {
    let mut rig = Rig::new();
    let picture = colour_bars();
    let (target, image) = rig.convert(&picture);
    // Spot values every video engineer knows: 100 % white, yellow, red, blue
    // and black in BT.709 limited range.
    let luma_at = |x: u32, y: u32| image.y[(y * OUT_W + x) as usize];
    let chroma_at = |x: u32, y: u32| {
        let at = ((y / 2) * OUT_W + (x / 2) * 2) as usize;
        (image.uv[at], image.uv[at + 1])
    };
    let bar = |n: u32| n * OUT_W / 8 + OUT_W / 16;
    assert_eq!(luma_at(bar(0), 100), 235);
    assert_eq!(chroma_at(bar(0), 100), (128, 128));
    assert_eq!(luma_at(bar(1), 100), 219);
    assert_eq!(chroma_at(bar(1), 100), (16, 138));
    assert_eq!(luma_at(bar(5), 100), 63);
    assert_eq!(chroma_at(bar(5), 100), (102, 240));
    assert_eq!(luma_at(bar(6), 100), 32);
    assert_eq!(chroma_at(bar(6), 100), (240, 118));
    assert_eq!(luma_at(bar(7), 100), 16);
    assert_eq!(chroma_at(bar(7), 100), (128, 128));
    drop(target);
    assert_tight(rig.check("colour bars", &picture));
}

#[test]
fn ramps_match_reference() {
    assert_tight(Rig::new().check("ramps", &ramps()));
}

#[test]
fn fine_chroma_detail_matches_reference() {
    assert_tight(Rig::new().check("fine chroma detail", &fine_chroma()));
}

#[test]
fn noise_matches_reference() {
    assert_tight(Rig::new().check("noise", &noise()));
}

/// Every one of the 16 777 216 RGB colours, through a 4096x4096 converter.
#[test]
fn every_rgb_colour_has_the_right_luma() {
    const SIDE: u32 = 4096;
    let graphics = GraphicsDevice::new().unwrap();
    let mut converter = Converter::new(&graphics, SIDE, SIDE, GpuTiming::Off).unwrap();
    let mut pool = TexturePool::new(graphics.device(), SIDE, SIDE, 1, 1).unwrap();
    let picture = Picture::from_fn(SIDE, SIDE, |x, y| {
        [
            ((x >> 8) | ((y >> 8) << 4)) as u8,
            (y & 255) as u8,
            (x & 255) as u8,
        ]
    });
    let view = upload(&graphics, &picture);
    let target = pool.acquire().unwrap().unwrap();
    converter.convert(&view, SIDE, SIDE, target.slot()).unwrap();
    let image = read_nv12(&graphics, &target).unwrap();

    let mut max = 0_u32;
    let mut max_real = 0.0_f64;
    let mut mismatched = 0_usize;
    for (at, &got) in image.y.iter().enumerate() {
        let want = ref_luma(picture.rgb((at % SIDE as usize) as i64, (at / SIDE as usize) as i64));
        let diff = (i32::from(got) - want.round() as i32).unsigned_abs();
        max = max.max(diff);
        mismatched += usize::from(diff != 0);
        max_real = max_real.max((f64::from(got) - want).abs());
    }
    println!(
        "all 2^24 colours             Y : max {max} | max vs real {max_real:.4} | mismatched {mismatched} of {}",
        image.y.len()
    );
    assert!(max <= 1);
    assert!(max_real <= 0.5 + 0.01);
    assert!(image.y.iter().all(|&y| (16..=235).contains(&y)));
    assert!(image.uv.iter().all(|&c| (16..=240).contains(&c)));
}

#[test]
fn smaller_16_9_source_is_scaled_to_fill() {
    let mut rig = Rig::new();
    let source = {
        let base = ramps();
        Picture::from_fn(1920, 1080, |x, y| {
            let [r, g, b] = base.rgb(i64::from(x * 4 / 3), i64::from(y * 4 / 3));
            [r as u8, g as u8, b as u8]
        })
    };
    assert_eq!(
        fit(1920, 1080, OUT_W, OUT_H),
        PictureRect {
            x: 0,
            y: 0,
            width: OUT_W,
            height: OUT_H
        }
    );
    let (luma, chroma) = rig.check("1920x1080 scaled", &source);
    // Hardware bilinear filtering has 8 bits of sub-texel precision, so a
    // scaled picture may be one more code value away from the ideal.
    assert!(luma.max <= 2 && chroma.max <= 2, "{luma:?} {chroma:?}");
    assert!(
        luma.mean <= 0.3 && chroma.mean <= 0.3,
        "{luma:?} {chroma:?}"
    );
}

#[test]
fn other_aspect_ratios_get_black_bars() {
    let mut rig = Rig::new();
    // 5:4 source: bars left and right.
    let source = Picture::from_fn(1280, 1024, |x, y| {
        [(x / 5) as u8, (y / 4) as u8, ((x + y) / 9) as u8]
    });
    let rect = fit(1280, 1024, OUT_W, OUT_H);
    assert_eq!(
        rect,
        PictureRect {
            x: 380,
            y: 0,
            width: 1800,
            height: 1440
        }
    );
    // Dirty the target first so the bars must really be cleared.
    let (dirty, _) = rig.convert(&noise());
    drop(dirty);
    let (target, image) = rig.convert(&source);
    drop(target);
    for y in 0..OUT_H {
        for x in (0..rect.x).chain(rect.x + rect.width..OUT_W) {
            assert_eq!(image.y[(y * OUT_W + x) as usize], 16, "luma bar at {x},{y}");
        }
    }
    for j in 0..OUT_H / 2 {
        for i in (0..rect.x / 2).chain((rect.x + rect.width) / 2..OUT_W / 2) {
            let at = (j * OUT_W + i * 2) as usize;
            assert_eq!(
                (image.uv[at], image.uv[at + 1]),
                (128, 128),
                "chroma bar at {i},{j}"
            );
        }
    }
    let (luma, chroma) = rig.check("1280x1024 letterboxed", &source);
    assert!(luma.max <= 2 && chroma.max <= 2, "{luma:?} {chroma:?}");

    // 21:9 source: bars above and below.
    let wide = Picture::from_fn(3440, 1440, |x, y| [(x / 14) as u8, (y / 6) as u8, 200]);
    assert_eq!(
        fit(3440, 1440, OUT_W, OUT_H),
        PictureRect {
            x: 0,
            y: 184,
            width: OUT_W,
            height: 1072
        }
    );
    let (luma, chroma) = rig.check("3440x1440 letterboxed", &wide);
    assert!(luma.max <= 2 && chroma.max <= 2, "{luma:?} {chroma:?}");
}

#[test]
fn fit_keeps_rectangles_even_and_inside() {
    for (w, h) in [
        (2560, 1440),
        (1920, 1080),
        (1280, 1024),
        (3440, 1440),
        (1, 1),
        (1, 5000),
        (5000, 1),
        (1366, 768),
        (1600, 900),
        (2559, 1439),
        (0, 0),
    ] {
        let rect = fit(w, h, OUT_W, OUT_H);
        assert!(rect.width >= 2 && rect.height >= 2, "{w}x{h} -> {rect:?}");
        assert!(rect.x + rect.width <= OUT_W && rect.y + rect.height <= OUT_H);
        for value in [rect.x, rect.y, rect.width, rect.height] {
            assert_eq!(value % 2, 0, "{w}x{h} -> {rect:?}");
        }
        assert!(
            rect.width == OUT_W || rect.height == OUT_H,
            "{w}x{h} -> {rect:?}"
        );
    }
}

/// The encoder shares the immediate context. Whatever state it leaves there
/// must not leak into the conversion, and the conversion must not disturb it.
#[test]
fn conversion_is_isolated_from_immediate_context_state() {
    let mut rig = Rig::new();
    let context = rig.graphics.context().clone();
    // Hostile state: a scissor that would clip everything but a corner and
    // a viewport that would shrink the draw.
    let raster_desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        ScissorEnable: true.into(),
        DepthClipEnable: true.into(),
        ..Default::default()
    };
    let mut raster: Option<ID3D11RasterizerState> = None;
    let viewport = D3D11_VIEWPORT {
        TopLeftX: 3.0,
        TopLeftY: 5.0,
        Width: 7.0,
        Height: 11.0,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let scissor = RECT {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };
    // SAFETY: descriptors and out-pointers refer to live locals.
    unsafe {
        rig.graphics
            .device()
            .CreateRasterizerState(&raw const raster_desc, Some(&raw mut raster))
            .unwrap();
        context.RSSetState(raster.as_ref());
        context.RSSetViewports(Some(&[viewport]));
        context.RSSetScissorRects(Some(&[scissor]));
    }

    assert_tight(rig.check("with hostile context state", &noise()));

    let mut viewports = [D3D11_VIEWPORT::default(); 1];
    let mut viewport_count = 1_u32;
    let mut scissors = [RECT::default(); 1];
    let mut scissor_count = 1_u32;
    // SAFETY: out-pointers refer to live locals sized as the counts say.
    unsafe {
        context.RSGetViewports(&raw mut viewport_count, Some(viewports.as_mut_ptr()));
        context.RSGetScissorRects(&raw mut scissor_count, Some(scissors.as_mut_ptr()));
    }
    // SAFETY: plain COM call on a live interface.
    let raster_after = unsafe { context.RSGetState() }.ok();
    assert_eq!(raster_after, raster, "rasterizer state was not restored");
    assert_eq!((viewport_count, viewports[0]), (1, viewport));
    assert_eq!((scissor_count, scissors[0]), (1, scissor));
}

#[test]
fn black_is_limited_range_black() {
    let rig = Rig::new();
    let mut pool = TexturePool::new(rig.graphics.device(), OUT_W, OUT_H, 0, 1).unwrap();
    let target = pool.acquire().unwrap().unwrap();
    rig.converter.clear_black(target.slot());
    let image = read_nv12(&rig.graphics, &target).unwrap();
    assert!(image.y.iter().all(|&y| y == 16));
    assert!(image.uv.iter().all(|&c| c == 128));
}

#[test]
fn output_textures_are_what_the_encoder_needs() {
    let graphics = GraphicsDevice::new().unwrap();
    let mut pool = TexturePool::new(graphics.device(), OUT_W, OUT_H, 2, 3).unwrap();
    let a = pool.acquire().unwrap().unwrap();
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the out-pointer refers to a live local.
    unsafe { a.GetDesc(&raw mut desc) };
    assert_eq!((desc.Width, desc.Height), (OUT_W, OUT_H));
    assert_eq!(desc.Format, DXGI_FORMAT_NV12);
    assert_eq!((desc.ArraySize, desc.MipLevels), (1, 1));
    let wanted = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0).cast_unsigned();
    assert_eq!(desc.BindFlags & wanted, wanted);

    // Held textures are never handed out twice; the pool grows to its cap.
    let b = pool.acquire().unwrap().unwrap();
    let c = pool.acquire().unwrap().unwrap();
    assert!(!a.ptr_eq(&b) && !b.ptr_eq(&c) && !a.ptr_eq(&c));
    assert_eq!(pool.len(), 3);
    assert!(pool.acquire().unwrap().is_none(), "the cap must hold");

    // A texture comes back only when the last clone is gone, from any thread.
    let b_clone = b.clone();
    drop(b);
    assert!(pool.acquire().unwrap().is_none());
    std::thread::spawn(move || drop(b_clone)).join().unwrap();
    let again = pool.acquire().unwrap().expect("the freed texture");
    assert!(!again.ptr_eq(&a) && !again.ptr_eq(&c));
    assert_eq!(pool.len(), 3);

    // Handles outlive the pool.
    drop(pool);
    // SAFETY: the out-pointer refers to a live local.
    unsafe { a.GetDesc(&raw mut desc) };
    assert_eq!(desc.Format, DXGI_FORMAT_NV12);
}

#[test]
fn gpu_timing_reports_plausible_times() {
    let graphics = GraphicsDevice::new().unwrap();
    let mut converter = Converter::new(&graphics, OUT_W, OUT_H, GpuTiming::On).unwrap();
    let mut pool = TexturePool::new(graphics.device(), OUT_W, OUT_H, 2, 2).unwrap();
    let view = upload(&graphics, &colour_bars());
    let mut times = Vec::new();
    for _ in 0..40 {
        let target = pool.acquire().unwrap().unwrap();
        converter
            .convert(&view, OUT_W, OUT_H, target.slot())
            .unwrap();
        std::thread::sleep(Duration::from_millis(2));
        times.extend(converter.take_gpu_time());
    }
    assert!(times.len() >= 20, "only {} timings came back", times.len());
    times.sort();
    println!(
        "conversion GPU time over {} samples: median {:?}, max {:?}",
        times.len(),
        times[times.len() / 2],
        times[times.len() - 1]
    );
    assert!(times[times.len() / 2] < Duration::from_millis(5));
}

#[test]
fn every_conversion_is_reported_finished_soon_after_it_was_issued() {
    let graphics = GraphicsDevice::new().unwrap();
    let mut converter = Converter::new(&graphics, OUT_W, OUT_H, GpuTiming::Off).unwrap();
    let mut pool = TexturePool::new(graphics.device(), OUT_W, OUT_H, 2, 2).unwrap();
    let view = upload(&graphics, &colour_bars());
    let mut waits = Vec::new();
    // More conversions than there are queries, so every query is reissued.
    for round in 0..3 * FINISHED_QUERIES {
        let target = pool.acquire().unwrap().unwrap();
        let id = converter
            .convert(&view, OUT_W, OUT_H, target.slot())
            .unwrap();
        let issued = std::time::Instant::now();
        // Polling only: `is_finished` must never be what makes the GPU run.
        while !converter.is_finished(id) {
            assert!(
                issued.elapsed() < Duration::from_secs(2),
                "conversion {round} was never reported finished"
            );
            std::thread::sleep(Duration::from_micros(50));
        }
        waits.push(issued.elapsed());
    }
    waits.sort();
    println!(
        "time from issuing a conversion to its finished report over {} conversions: median {:?}, max {:?}",
        waits.len(),
        waits[waits.len() / 2],
        waits[waits.len() - 1]
    );
    assert!(waits[waits.len() / 2] < Duration::from_millis(16));
}
