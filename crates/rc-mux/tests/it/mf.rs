//! Reads files through the Media Foundation source reader, the reader behind
//! the built-in Windows players. It is stricter than ffmpeg about damaged
//! tails and ignores edit lists in non-fragmented files, so every file the
//! writers produce is checked with both.

use std::path::Path;
use std::sync::Once;

use windows::Win32::Media::MediaFoundation::{
    IMFSample, IMFSourceReader, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_VERSION, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFSTARTUP_FULL, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

/// 100 ns units per second (Media Foundation time).
pub const HNS: f64 = 1e7;

#[derive(Debug, Clone, Default)]
pub struct MfStream {
    pub video: bool,
    /// Presentation time of every sample, in 100 ns units.
    pub timestamps: Vec<i64>,
    /// End of the last sample, in 100 ns units.
    pub end: i64,
    pub bytes: u64,
    pub error: Option<String>,
}

impl MfStream {
    pub fn first(&self) -> i64 {
        self.timestamps.first().copied().unwrap_or(-1)
    }
    pub fn end_s(&self) -> f64 {
        self.end as f64 / HNS
    }
}

#[derive(Debug, Clone, Default)]
pub struct MfFile {
    /// `MF_PD_DURATION` in seconds, if the source reports one.
    pub duration: Option<f64>,
    pub streams: Vec<MfStream>,
}

impl MfFile {
    pub fn video(&self) -> &MfStream {
        self.streams
            .iter()
            .find(|s| s.video)
            .unwrap_or_else(|| unreachable!("no video stream"))
    }
    pub fn audio(&self) -> Option<&MfStream> {
        self.streams.iter().find(|s| !s.video)
    }
    /// No stream ended with an error.
    pub fn clean(&self) -> bool {
        self.streams.iter().all(|s| s.error.is_none())
    }
}

fn startup() {
    static START: Once = Once::new();
    START.call_once(|| {
        // SAFETY: plain initialisation calls; Media Foundation stays started
        // for the life of the test process.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
    });
    // SAFETY: initialises COM on the calling test thread; calling it again on
    // a thread that is already initialised is harmless.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn open(path: &Path) -> Result<IMFSourceReader, String> {
    startup();
    let url = HSTRING::from(path.as_os_str());
    // SAFETY: `url` is a valid, NUL-terminated wide string for the call.
    unsafe { MFCreateSourceReaderFromURL(&url, None) }.map_err(|e| e.to_string())
}

const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const MEDIA_SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// Reads every compressed sample of every stream (no decoding).
///
/// # Errors
/// The source reader refused the file.
pub fn read(path: &Path) -> Result<MfFile, String> {
    let reader = open(path)?;
    let mut file = MfFile::default();
    // SAFETY: `reader` is a live source reader. The PROPVARIANT is only read:
    // its first two bytes are the variant type and, for VT_UI8 (21), bytes
    // 8..16 hold the value.
    unsafe {
        if let Ok(pv) = reader.GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION) {
            let p = (&raw const pv).cast::<u8>();
            let vt = std::ptr::read_unaligned(p.cast::<u16>());
            let v = std::ptr::read_unaligned(p.add(8).cast::<u64>());
            if vt == 21 {
                file.duration = Some(v as f64 / HNS);
            }
        }
    }
    let mut kinds = Vec::new();
    for i in 0..8u32 {
        // SAFETY: `reader` is live; a failing index ends the enumeration.
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(i, 0) }) else {
            break;
        };
        // SAFETY: `mt` is a live media type.
        let major = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }.map_err(|e| e.to_string())?;
        kinds.push((i, major == MFMediaType_Video));
    }
    for (i, video) in kinds {
        // One reader per stream, so a stream is read to its end on its own.
        let reader = open(path)?;
        // SAFETY: `reader` is live and `i` is a stream index it reported.
        unsafe {
            reader
                .SetStreamSelection(ALL_STREAMS, false)
                .map_err(|e| e.to_string())?;
            reader
                .SetStreamSelection(i, true)
                .map_err(|e| e.to_string())?;
        }
        let mut stream = MfStream {
            video,
            ..MfStream::default()
        };
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            // SAFETY: the out pointers are valid for the synchronous call.
            let r = unsafe {
                reader.ReadSample(
                    i,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
            };
            if let Err(e) = r {
                stream.error = Some(e.to_string());
                break;
            }
            if let Some(s) = sample {
                // SAFETY: `s` is a live sample.
                let (duration, len) = unsafe {
                    (
                        s.GetSampleDuration().unwrap_or(0),
                        s.GetTotalLength().unwrap_or(0),
                    )
                };
                stream.timestamps.push(ts);
                stream.end = ts + duration;
                stream.bytes += u64::from(len);
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
            if flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
                stream.error = Some("MF_SOURCE_READERF_ERROR".into());
                break;
            }
        }
        file.streams.push(stream);
    }
    Ok(file)
}

/// The audio track decoded by Media Foundation's AAC decoder.
#[derive(Debug, Clone, Default)]
pub struct MfPcm {
    /// Presentation time of the first decoded sample, 100 ns units.
    pub first_ts: i64,
    pub sample_rate: u32,
    pub channels: u32,
    /// Interleaved 16-bit samples.
    pub samples: Vec<i16>,
}

impl MfPcm {
    /// The first channel only.
    pub fn left(&self) -> Vec<i16> {
        self.samples
            .iter()
            .step_by(self.channels.max(1) as usize)
            .copied()
            .collect()
    }
    /// Presentation time of the first decoded sample, in audio samples.
    pub fn first_sample(&self) -> i64 {
        (self.first_ts as f64 * f64::from(self.sample_rate) / HNS).round() as i64
    }
}

/// Decodes the first audio stream to 16-bit PCM with Media Foundation.
///
/// # Errors
/// The file has no audio stream or the decoder failed.
pub fn decode_audio(path: &Path) -> Result<MfPcm, String> {
    let reader = open(path)?;
    let mut index = None;
    for i in 0..8u32 {
        // SAFETY: `reader` is live; a failing index ends the enumeration.
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(i, 0) }) else {
            break;
        };
        // SAFETY: `mt` is a live media type.
        if unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }.ok() == Some(MFMediaType_Audio) {
            index = Some(i);
            break;
        }
    }
    let index = index.ok_or_else(|| "no audio stream".to_owned())?;
    let mut pcm = MfPcm::default();
    // SAFETY: `reader` is live, `index` is its audio stream, and the media
    // type passed in is a freshly created, fully initialised object.
    unsafe {
        reader
            .SetStreamSelection(ALL_STREAMS, false)
            .map_err(|e| e.to_string())?;
        reader
            .SetStreamSelection(index, true)
            .map_err(|e| e.to_string())?;
        let want = MFCreateMediaType().map_err(|e| e.to_string())?;
        want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| e.to_string())?;
        want.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| e.to_string())?;
        reader
            .SetCurrentMediaType(index, None, &want)
            .map_err(|e| e.to_string())?;
        let got = reader
            .GetCurrentMediaType(index)
            .map_err(|e| e.to_string())?;
        pcm.sample_rate = got.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
        pcm.channels = got.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
        let bits = got.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
        if bits != 16 {
            return Err(format!("decoder outputs {bits}-bit samples"));
        }
    }
    let mut first = true;
    loop {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: the out pointers are valid for the synchronous call.
        unsafe {
            reader
                .ReadSample(
                    index,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| e.to_string())?;
        }
        if let Some(s) = sample {
            if first {
                pcm.first_ts = ts;
                first = false;
            }
            // SAFETY: the buffer is locked for the duration of the copy and
            // `data`/`len` describe exactly the locked bytes.
            unsafe {
                let buffer = s.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
                let mut data = std::ptr::null_mut();
                let mut len = 0u32;
                buffer
                    .Lock(&mut data, None, Some(&mut len))
                    .map_err(|e| e.to_string())?;
                let bytes = std::slice::from_raw_parts(data, len as usize);
                pcm.samples.extend(
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| i16::from_le_bytes(*b)),
                );
                buffer.Unlock().map_err(|e| e.to_string())?;
            }
        }
        if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            break;
        }
        if flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
            return Err("MF_SOURCE_READERF_ERROR".into());
        }
    }
    Ok(pcm)
}
