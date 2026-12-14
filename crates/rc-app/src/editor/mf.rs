//! Media Foundation readers for the editor: decoded video frames (GPU decoding and scaling
//! through a D3D11 device when it can be had) and decoded audio as 48 kHz stereo float.
//!
//! The Source Reader with advanced video processing decodes on the GPU, converts to RGB32 and
//! scales to the preview size there; only a frame that is shown is copied to memory (when its
//! buffer is locked). Frames decoded on the way to a target are dropped unlocked.
#![expect(unsafe_code, reason = "Media Foundation and D3D11 FFI")]

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail};
use eframe::egui::Color32;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFSourceReader,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_CONSTANTS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_VERSION, MFAudioFormat_Float,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{GUID, HSTRING, Interface};

/// Output sample rate and channels of [`AudioReader`].
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// Lowest GPU scheduling priority a process may ask for without privileges: decoding for the
/// preview yields to the game and to the recorder's encoder.
const GPU_PRIORITY: i32 = -7;

pub(crate) fn stream(constant: MF_SOURCE_READER_CONSTANTS) -> u32 {
    u32::from_ne_bytes(constant.0.to_ne_bytes())
}

pub(crate) fn to_duration(hns: i64) -> Duration {
    Duration::from_nanos(u64::try_from(hns).unwrap_or(0).saturating_mul(100))
}

fn to_hns(t: Duration) -> i64 {
    i64::try_from(t.as_nanos() / 100).unwrap_or(i64::MAX)
}

/// COM (multithreaded) and Media Foundation for the calling thread, for as long as it lives.
#[derive(Debug)]
pub struct MfThread {
    com: bool,
}

impl MfThread {
    pub fn start() -> anyhow::Result<Self> {
        // SAFETY: initialises COM on this thread; balanced by CoUninitialize in Drop when it
        // succeeded. The thread is ours, created for the editor's media work.
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        // SAFETY: reference-counted start of Media Foundation, balanced by MFShutdown in Drop.
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com {
                // SAFETY: balances the successful CoInitializeEx above.
                unsafe { CoUninitialize() };
            }
            return Err(e).context("MFStartup");
        }
        Ok(Self { com })
    }
}

impl Drop for MfThread {
    fn drop(&mut self) {
        // SAFETY: balances the MFStartup in `start`; every reader of this thread was dropped
        // before (they are declared after this guard by every user).
        let _ = unsafe { MFShutdown() };
        if self.com {
            // SAFETY: balances the successful CoInitializeEx in `start`.
            unsafe { CoUninitialize() };
        }
    }
}

/// A D3D11 device on the default adapter, shared with Media Foundation for GPU decoding.
#[derive(Debug, Clone)]
pub struct Gpu {
    manager: IMFDXGIDeviceManager,
    _device: ID3D11Device,
}

impl Gpu {
    pub fn new() -> anyhow::Result<Self> {
        let mut device = None;
        // SAFETY: creates a device on the default hardware adapter; the out pointer is a live
        // local.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                None,
            )
        }
        .context("D3D11CreateDevice")?;
        let device: ID3D11Device = device.context("D3D11CreateDevice returned no device")?;
        // SAFETY: plain COM calls on the live device. Media Foundation uses the device from
        // its own threads, which requires multithread protection.
        unsafe {
            let context = device.GetImmediateContext()?;
            let multithread: ID3D11Multithread = context.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            if let Ok(dxgi) = device.cast::<IDXGIDevice>()
                && let Err(error) = dxgi.SetGPUThreadPriority(GPU_PRIORITY)
            {
                tracing::info!(%error, "GPU priority not lowered");
            }
        }
        let mut token = 0u32;
        let mut manager = None;
        // SAFETY: both out pointers are live locals.
        unsafe { MFCreateDXGIDeviceManager(&raw mut token, &raw mut manager) }
            .context("MFCreateDXGIDeviceManager")?;
        let manager: IMFDXGIDeviceManager = manager.context("no DXGI device manager")?;
        // SAFETY: hands the live device to the manager with the token it gave.
        unsafe { manager.ResetDevice(&device, token) }.context("ResetDevice")?;
        Ok(Self {
            manager,
            _device: device,
        })
    }
}

pub(crate) fn open(
    path: &Path,
    attributes: Option<&IMFAttributes>,
) -> anyhow::Result<IMFSourceReader> {
    let url = HSTRING::from(path.as_os_str());
    // SAFETY: `url` is a NUL-terminated wide string that outlives the call.
    unsafe { MFCreateSourceReaderFromURL(&url, attributes) }.context("opening the file")
}

fn seek(reader: &IMFSourceReader, t: Duration) -> anyhow::Result<()> {
    let position = PROPVARIANT::from(to_hns(t));
    // SAFETY: GUID_NULL selects 100 ns units; `position` is a VT_I8 that outlives the call.
    unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &raw const position) }.context("seeking")
}

/// One sample of a stream: its time and the sample, or the end of the stream.
pub(crate) fn read(
    reader: &IMFSourceReader,
    index: u32,
) -> anyhow::Result<Option<(Duration, IMFSample, bool)>> {
    loop {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: synchronous read; every out pointer is a live local.
        unsafe {
            reader.ReadSample(
                index,
                0,
                None,
                Some(&raw mut flags),
                Some(&raw mut ts),
                Some(&raw mut sample),
            )
        }
        .context("reading the file")?;
        let flag = |f: windows::Win32::Media::MediaFoundation::MF_SOURCE_READER_FLAG| {
            flags & u32::from_ne_bytes(f.0.to_ne_bytes()) != 0
        };
        if flag(MF_SOURCE_READERF_ERROR) {
            bail!("the file could not be decoded");
        }
        let changed = flag(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED);
        if let Some(sample) = sample {
            return Ok(Some((to_duration(ts), sample, changed)));
        }
        if flag(MF_SOURCE_READERF_ENDOFSTREAM) {
            return Ok(None);
        }
    }
}

/// Decoded RGB pictures of the first video stream, scaled to a chosen size when the system
/// can.
#[derive(Debug)]
pub struct VideoReader {
    reader: IMFSourceReader,
    width: usize,
    height: usize,
    /// Bytes per row of a contiguous buffer (negative: bottom-up).
    stride: isize,
}

impl VideoReader {
    /// Opens `path` for pictures of `width` x `height` (or the file's own size if scaling is
    /// refused).
    pub fn open(path: &Path, gpu: Option<&Gpu>, width: u32, height: u32) -> anyhow::Result<Self> {
        let mut attributes = None;
        // SAFETY: the out pointer is a live local.
        unsafe { MFCreateAttributes(&raw mut attributes, 3) }?;
        let attributes: IMFAttributes = attributes.context("no attributes")?;
        // SAFETY: plain attribute setters on a live store.
        unsafe {
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            if let Some(gpu) = gpu {
                attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gpu.manager)?;
                attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            }
        }
        let reader = open(path, Some(&attributes))?;
        let video = stream(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
        // SAFETY: plain calls on the live reader and a new media type.
        unsafe {
            reader.SetStreamSelection(stream(MF_SOURCE_READER_ALL_STREAMS), false)?;
            reader
                .SetStreamSelection(video, true)
                .context("the file has no video")?;
            let scaled = Self::output_type(Some((width, height)))?;
            if let Err(error) = reader.SetCurrentMediaType(video, None, &scaled) {
                tracing::info!(%error, width, height, "scaled output refused; decoding at full size");
                reader
                    .SetCurrentMediaType(video, None, &Self::output_type(None)?)
                    .context("the video cannot be decoded")?;
            }
        }
        let mut this = Self {
            reader,
            width: 0,
            height: 0,
            stride: 0,
        };
        this.read_format()?;
        Ok(this)
    }

    fn output_type(size: Option<(u32, u32)>) -> anyhow::Result<IMFMediaType> {
        // SAFETY: plain calls on a new media type.
        unsafe {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            if let Some((w, h)) = size {
                t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
                // Top-down rows.
                t.SetUINT32(&MF_MT_DEFAULT_STRIDE, w.saturating_mul(4))?;
            }
            Ok(t)
        }
    }

    fn read_format(&mut self) -> anyhow::Result<()> {
        let video = stream(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
        // SAFETY: plain calls on the live reader's current type.
        let (size, stride) = unsafe {
            let t = self.reader.GetCurrentMediaType(video)?;
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let stride = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok();
            (size, stride)
        };
        self.width = usize::try_from(size >> 32)?;
        self.height = usize::try_from(size & 0xFFFF_FFFF)?;
        let row = isize::try_from(self.width.saturating_mul(4))?;
        self.stride = stride.map_or(row, |s| {
            isize::try_from(i32::from_ne_bytes(s.to_ne_bytes())).unwrap_or(row)
        });
        Ok(())
    }

    pub fn size(&self) -> [usize; 2] {
        [self.width, self.height]
    }

    pub fn seek(&self, t: Duration) -> anyhow::Result<()> {
        seek(&self.reader, t)
    }

    /// The next decoded picture and its time; `None` at the end.
    pub fn next(&mut self) -> anyhow::Result<Option<(Duration, IMFSample)>> {
        let video = stream(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
        match read(&self.reader, video)? {
            Some((t, sample, changed)) => {
                if changed {
                    self.read_format()?;
                }
                Ok(Some((t, sample)))
            }
            None => Ok(None),
        }
    }

    /// Copies a picture from [`next`](Self::next) into `out` (opaque RGBA, `size()` pixels).
    pub fn copy(&self, sample: &IMFSample, out: &mut Vec<Color32>) -> anyhow::Result<()> {
        let [w, h] = [self.width, self.height];
        out.clear();
        out.reserve(w.saturating_mul(h));
        // SAFETY: the sample's first buffer is locked for reading below and unlocked before
        // the end of the block; rows are read only inside the locked range: `pitch` and the
        // row count come from the lock or the media type, and every row holds `w` BGRX
        // pixels.
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
                let mut base = std::ptr::null_mut();
                let mut pitch = 0i32;
                buffer2d.Lock2D(&raw mut base, &raw mut pitch)?;
                let pitch = isize::try_from(pitch)?;
                copy_rows(base, pitch, w, h, out);
                buffer2d.Unlock2D()?;
            } else {
                let mut base = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&raw mut base, None, Some(&raw mut len))?;
                let needed = self.stride.unsigned_abs().saturating_mul(h);
                if usize::try_from(len)? >= needed {
                    let first = if self.stride < 0 {
                        base.offset(
                            self.stride.saturating_neg() * isize::try_from(h.saturating_sub(1))?,
                        )
                    } else {
                        base
                    };
                    copy_rows(first, self.stride, w, h, out);
                }
                buffer.Unlock()?;
            }
        }
        if out.len() != w.saturating_mul(h) {
            bail!("the decoder returned a picture of an unexpected size");
        }
        Ok(())
    }
}

/// Appends `h` rows of `w` BGRX pixels, the first at `first`, `pitch` bytes apart.
///
/// # Safety
/// Every row `first + y * pitch` for `y < h` must be readable for `w * 4` bytes.
// SAFETY: an unsafe fn only so that callers state the invariant above; the one unsafe
// operation inside relies on it.
unsafe fn copy_rows(first: *const u8, pitch: isize, w: usize, h: usize, out: &mut Vec<Color32>) {
    for y in 0..h {
        let Ok(y) = isize::try_from(y) else { return };
        // SAFETY: the caller guarantees the row is readable for `w * 4` bytes.
        let row = unsafe { std::slice::from_raw_parts(first.offset(y * pitch), w * 4) };
        out.extend(
            row.as_chunks::<4>()
                .0
                .iter()
                .map(|&[b, g, r, _]| Color32::from_rgb(r, g, b)),
        );
    }
}

/// Decoded sound of the first audio stream as interleaved 48 kHz stereo `f32`.
#[derive(Debug)]
pub struct AudioReader {
    reader: IMFSourceReader,
}

impl AudioReader {
    /// `Ok(None)` if the file has no sound.
    pub fn open(path: &Path) -> anyhow::Result<Option<Self>> {
        let reader = open(path, None)?;
        let audio = stream(MF_SOURCE_READER_FIRST_AUDIO_STREAM);
        // SAFETY: plain calls on the live reader and a new media type.
        unsafe {
            reader.SetStreamSelection(stream(MF_SOURCE_READER_ALL_STREAMS), false)?;
            if reader.SetStreamSelection(audio, true).is_err() {
                return Ok(None);
            }
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(AUDIO_CHANNELS))?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
            t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(AUDIO_CHANNELS) * 4)?;
            t.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                AUDIO_RATE * u32::from(AUDIO_CHANNELS) * 4,
            )?;
            reader
                .SetCurrentMediaType(audio, None, &t)
                .context("the sound cannot be decoded")?;
        }
        Ok(Some(Self { reader }))
    }

    pub fn seek(&self, t: Duration) -> anyhow::Result<()> {
        seek(&self.reader, t)
    }

    /// Appends the next block of samples to `out` and returns its start time; `None` at the
    /// end.
    pub fn next(&self, out: &mut Vec<f32>) -> anyhow::Result<Option<Duration>> {
        let audio = stream(MF_SOURCE_READER_FIRST_AUDIO_STREAM);
        let Some((t, sample, _)) = read(&self.reader, audio)? else {
            return Ok(None);
        };
        // SAFETY: the contiguous buffer is locked for reading, read within its current
        // length and unlocked before the block ends.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut base = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&raw mut base, None, Some(&raw mut len))?;
            let bytes = std::slice::from_raw_parts(base.cast_const(), usize::try_from(len)?);
            out.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| f32::from_le_bytes(b)),
            );
            buffer.Unlock()?;
        }
        Ok(Some(t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_convert_both_ways() {
        assert_eq!(to_duration(10_000_000), Duration::from_secs(1));
        assert_eq!(to_duration(-5), Duration::ZERO);
        assert_eq!(to_hns(Duration::from_millis(1500)), 15_000_000);
    }

    /// Decodes a few frames of `RC_EDITOR_PROBE` (a real clip) and reports the speed.
    #[test]
    #[ignore = "needs a real clip in RC_EDITOR_PROBE"]
    fn probe_decoding() {
        let path = std::path::PathBuf::from(std::env::var("RC_EDITOR_PROBE").unwrap());
        let _mf = MfThread::start().unwrap();
        let gpu = Gpu::new().unwrap();
        let mut reader = VideoReader::open(&path, Some(&gpu), 1280, 720).unwrap();
        println!("size {:?}", reader.size());
        let begin = std::time::Instant::now();
        let mut pixels = Vec::new();
        let mut n = 0;
        reader.seek(Duration::from_secs(4)).unwrap();
        while let Some((t, sample)) = reader.next().unwrap() {
            if n == 0 {
                println!("first after seek at {t:?}");
                reader.copy(&sample, &mut pixels).unwrap();
            }
            n += 1;
            if n == 240 {
                reader.copy(&sample, &mut pixels).unwrap();
                break;
            }
        }
        println!("{n} frames in {:?}", begin.elapsed());
        let audio = AudioReader::open(&path).unwrap().unwrap();
        audio.seek(Duration::from_secs(4)).unwrap();
        let mut sound = Vec::new();
        let t = audio.next(&mut sound).unwrap();
        println!("audio {t:?} {} samples", sound.len());
    }
}
