//! Media Foundation AAC-LC encoder (`CLSID_AACMFTEncoder`).

use std::mem::ManuallyDrop;

use windows::Win32::Media::MediaFoundation::{
    AACMFTEncoder, IMFMediaBuffer, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

use crate::adts::AscInfo;
use crate::error::{Context, Error};

/// Samples per channel in one AAC-LC frame.
pub const FRAME_SAMPLES: usize = 1024;
/// Output bitrate, bits per second.
pub const BITRATE: u32 = 192_000;
/// Priming delay of the Media Foundation AAC encoder, in samples, measured
/// on this machine by encoding impulses and locating them in ffmpeg's
/// decode of the ADTS output (`audio_probe --impulse`): impulses at input
/// samples 1500, 10000, 60000 and 140000 decode at exactly the same
/// positions, and N input frames give N packets. The encoder compensates
/// its own look-ahead: the first packet decodes to silence, so the first
/// 1024 input samples of a stream (the first 21 ms after the epoch) are
/// not reproduced. Every later sample is at its timeline position.
pub const ENCODER_DELAY: u32 = 0;

const CHANNELS: u32 = 2;
const RATE: u32 = rc_core::AUDIO_SAMPLE_RATE;
/// HEAACWAVEINFO fields that precede the AudioSpecificConfig in
/// `MF_MT_USER_DATA`.
const HEAAC_INFO_LEN: usize = 12;
/// AAC-LC, level 2 (`0x29`).
const PROFILE_LEVEL_AAC_LC_L2: u32 = 0x29;
const IN_FRAME_BYTES: usize = FRAME_SAMPLES * 4;
/// 100 ns units per 1024-sample frame, rounded; only used as the sample
/// duration hint, timestamps are computed exactly.
const FRAME_HNS: i64 = 213_333;

/// A synchronous AAC-LC encoder: 48 kHz stereo 16-bit in, raw AAC frames out.
#[derive(Debug)]
pub struct AacEncoder {
    mft: IMFTransform,
    asc: Vec<u8>,
    in_sample: IMFSample,
    in_buffer: IMFMediaBuffer,
    out_sample: Option<IMFSample>,
    out_buffer: Option<IMFMediaBuffer>,
    frames_in: i64,
    scratch: Vec<u8>,
}

fn new_buffer_sample(bytes: u32) -> Result<(IMFSample, IMFMediaBuffer), Error> {
    // SAFETY: plain MF factory calls.
    let sample = unsafe { MFCreateSample() }.ctx("MFCreateSample")?;
    // SAFETY: MFCreateMemoryBuffer only allocates; Media Foundation is
    // started (caller precondition) and the result is an owned COM pointer.
    let buffer = unsafe { MFCreateMemoryBuffer(bytes) }.ctx("MFCreateMemoryBuffer")?;
    // SAFETY: both objects are valid; the sample takes its own reference.
    unsafe { sample.AddBuffer(&buffer) }.ctx("IMFSample::AddBuffer")?;
    Ok((sample, buffer))
}

impl AacEncoder {
    /// Creates the encoder. Media Foundation must be started and COM
    /// initialised on this thread.
    pub fn new() -> Result<Self, Error> {
        let mft: IMFTransform =
            // SAFETY: COM is initialised on this thread (caller precondition);
            // this activates an in-process MFT and returns an owned pointer.
            unsafe { CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER) }
                .ctx("CoCreateInstance(CLSID_AACMFTEncoder)")?;

        // SAFETY: attribute setters on media types we own; every GUID pointer
        // is to a static and every media type outlives the call using it.
        unsafe {
            let out = MFCreateMediaType().ctx("MFCreateMediaType")?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .ctx("out major")?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .ctx("out subtype")?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .ctx("out bits")?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)
                .ctx("out rate")?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)
                .ctx("out channels")?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, BITRATE / 8)
                .ctx("out bitrate")?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .ctx("out payload type")?;
            out.SetUINT32(
                &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
                PROFILE_LEVEL_AAC_LC_L2,
            )
            .ctx("out profile")?;
            mft.SetOutputType(0, &out, 0).ctx("AAC SetOutputType")?;

            let inp = MFCreateMediaType().ctx("MFCreateMediaType")?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .ctx("in major")?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .ctx("in subtype")?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .ctx("in bits")?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)
                .ctx("in rate")?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)
                .ctx("in channels")?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 2)
                .ctx("in align")?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * CHANNELS * 2)
                .ctx("in bytes/s")?;
            mft.SetInputType(0, &inp, 0).ctx("AAC SetInputType")?;
        }

        let asc = Self::read_asc(&mft)?;
        let info = AscInfo::parse(&asc)?;
        if info.object_type != 2 {
            return Err(Error::UnexpectedEncoderFormat("object type is not AAC-LC"));
        }
        if info.sample_rate() != Some(RATE) || info.channel_configuration != 2 {
            return Err(Error::UnexpectedEncoderFormat("not 48 kHz stereo"));
        }

        // SAFETY: plain COM call.
        let stream_info = unsafe { mft.GetOutputStreamInfo(0) }.ctx("GetOutputStreamInfo")?;
        let provides = stream_info.dwFlags
            & u32::try_from(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0).unwrap_or(0)
            != 0;
        let (out_sample, out_buffer) = if provides {
            (None, None)
        } else {
            let (s, b) = new_buffer_sample(stream_info.cbSize.max(8192))?;
            (Some(s), Some(b))
        };
        let (in_sample, in_buffer) =
            new_buffer_sample(u32::try_from(IN_FRAME_BYTES).unwrap_or(4096))?;

        // SAFETY: plain COM calls on a configured MFT.
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("BEGIN_STREAMING")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("START_OF_STREAM")?;
        }
        tracing::debug!(asc = ?asc, provides, "AAC encoder ready");
        Ok(Self {
            mft,
            asc,
            in_sample,
            in_buffer,
            out_sample,
            out_buffer,
            frames_in: 0,
            scratch: Vec::with_capacity(2048),
        })
    }

    fn read_asc(mft: &IMFTransform) -> Result<Vec<u8>, Error> {
        // SAFETY: plain COM calls; `user` is sized from GetBlobSize.
        unsafe {
            let ty = mft.GetOutputCurrentType(0).ctx("GetOutputCurrentType")?;
            let size = ty
                .GetBlobSize(&MF_MT_USER_DATA)
                .ctx("MF_MT_USER_DATA size")?;
            let mut user = vec![0u8; usize::try_from(size).unwrap_or(0)];
            ty.GetBlob(&MF_MT_USER_DATA, &mut user, None)
                .ctx("MF_MT_USER_DATA")?;
            let asc = user
                .get(HEAAC_INFO_LEN..)
                .ok_or(Error::BadAudioSpecificConfig)?;
            if asc.len() < 2 {
                return Err(Error::BadAudioSpecificConfig);
            }
            Ok(asc.to_vec())
        }
    }

    /// The MPEG-4 AudioSpecificConfig of the output.
    #[must_use]
    pub fn audio_specific_config(&self) -> &[u8] {
        &self.asc
    }

    /// Encodes exactly one frame of interleaved stereo PCM
    /// (`FRAME_SAMPLES * 2` values) and passes every AAC frame that comes out
    /// to `emit`.
    pub fn encode(&mut self, pcm: &[i16], emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
        if pcm.len() != FRAME_SAMPLES * 2 {
            return Err(Error::UnexpectedEncoderFormat(
                "input is not one 1024-sample frame",
            ));
        }
        // SAFETY: the buffer was created with IN_FRAME_BYTES capacity and is
        // locked only here; we write exactly IN_FRAME_BYTES and unlock before
        // handing the sample to the MFT. The MFT copies input into its own
        // frame buffer and asks for more input (NEED_MORE_INPUT) only once it
        // has finished with the previous sample, so reusing it is safe.
        unsafe {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max = 0u32;
            self.in_buffer
                .Lock(&mut ptr, Some(&mut max), None)
                .ctx("input Lock")?;
            if ptr.is_null() || usize::try_from(max).unwrap_or(0) < IN_FRAME_BYTES {
                let _ = self.in_buffer.Unlock();
                return Err(Error::UnexpectedEncoderFormat("input buffer too small"));
            }
            let dst = std::slice::from_raw_parts_mut(ptr, IN_FRAME_BYTES);
            for (d, s) in dst.as_chunks_mut::<2>().0.iter_mut().zip(pcm) {
                *d = s.to_le_bytes();
            }
            self.in_buffer.Unlock().ctx("input Unlock")?;
            self.in_buffer
                .SetCurrentLength(u32::try_from(IN_FRAME_BYTES).unwrap_or(0))
                .ctx("input SetCurrentLength")?;
            let time = rc_core::rescale(self.frames_in, RATE, 10_000_000).unwrap_or(0);
            self.in_sample.SetSampleTime(time).ctx("SetSampleTime")?;
            self.in_sample
                .SetSampleDuration(FRAME_HNS)
                .ctx("SetSampleDuration")?;
            self.mft
                .ProcessInput(0, &self.in_sample, 0)
                .ctx("AAC ProcessInput")?;
        }
        self.frames_in += i64::try_from(FRAME_SAMPLES).unwrap_or(1024);
        self.pull(emit)
    }

    /// Flushes the encoder's look-ahead at end of stream.
    pub fn drain(&mut self, emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
        // SAFETY: plain COM calls.
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .ctx("END_OF_STREAM")?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .ctx("DRAIN")?;
        }
        self.pull(emit)
    }

    fn pull(&mut self, emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
        loop {
            if let Some(b) = &self.out_buffer {
                // SAFETY: plain COM call on our own buffer.
                unsafe { b.SetCurrentLength(0) }.ctx("output SetCurrentLength")?;
            }
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(self.out_sample.clone()),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: `out` holds one valid output buffer descriptor whose
            // sample (if any) we own a reference to; the MFT fills it.
            let result = unsafe { self.mft.ProcessOutput(0, &mut out, &mut status) };
            let [entry] = &mut out;
            // SAFETY: we take back exactly the references stored in the
            // descriptor (ours, or the MFT's if it provides samples), so each
            // is released once.
            let (sample, events) = unsafe {
                (
                    ManuallyDrop::take(&mut entry.pSample),
                    ManuallyDrop::take(&mut entry.pEvents),
                )
            };
            drop(events);
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => {
                    return Err(Error::Windows {
                        context: "AAC ProcessOutput",
                        source: e,
                    });
                }
            }
            let Some(sample) = sample else {
                continue;
            };
            // SAFETY: the sample holds the encoded frame; the contiguous
            // buffer is locked for the duration of the copy only.
            unsafe {
                let buffer = sample
                    .ConvertToContiguousBuffer()
                    .ctx("ConvertToContiguousBuffer")?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                buffer
                    .Lock(&mut ptr, None, Some(&mut len))
                    .ctx("output Lock")?;
                self.scratch.clear();
                if !ptr.is_null() {
                    self.scratch.extend_from_slice(std::slice::from_raw_parts(
                        ptr,
                        usize::try_from(len).unwrap_or(0),
                    ));
                }
                buffer.Unlock().ctx("output Unlock")?;
            }
            if !self.scratch.is_empty() {
                emit(&self.scratch);
            }
        }
    }
}
