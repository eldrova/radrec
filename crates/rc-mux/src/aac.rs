//! AAC sample entry support: AudioSpecificConfig checks and the `esds` box.

use rc_core::{AudioCodec, AudioTrackConfig};

use crate::Error;
use crate::boxes::BoxBuf;

const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Checks that the AudioSpecificConfig agrees with the track config and
/// returns it.
pub(crate) fn checked_asc(config: &AudioTrackConfig) -> Result<&[u8], Error> {
    let AudioCodec::AacLc {
        audio_specific_config: asc,
    } = &config.codec;
    let (b0, b1) = match asc.as_ref() {
        [b0, b1, ..] => (*b0, *b1),
        _ => return Err(Error::Aac("AudioSpecificConfig is shorter than 2 bytes")),
    };
    let object_type = b0 >> 3;
    if object_type != 2 {
        return Err(Error::Aac("AudioSpecificConfig is not AAC-LC"));
    }
    let freq_index = ((b0 & 0x07) << 1) | (b1 >> 7);
    let channels = (b1 >> 3) & 0x0F;
    if let Some(rate) = SAMPLE_RATES.get(usize::from(freq_index)) {
        if *rate != config.sample_rate {
            return Err(Error::Aac(
                "AudioSpecificConfig sample rate differs from the track",
            ));
        }
    } else if freq_index != 15 {
        return Err(Error::Aac(
            "AudioSpecificConfig has a reserved sample rate index",
        ));
    }
    if channels != 0 && u16::from(channels) != config.channels {
        return Err(Error::Aac(
            "AudioSpecificConfig channel count differs from the track",
        ));
    }
    if config.sample_rate == 0 || config.samples_per_frame == 0 {
        return Err(Error::InvalidConfig(
            "audio sample rate or frame size is zero",
        ));
    }
    Ok(asc)
}

/// Bitrate figures for the decoder config descriptor.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AacRates {
    pub buffer_size: u32,
    pub max_bitrate: u32,
    pub avg_bitrate: u32,
}

impl AacRates {
    /// Figures known before any sample is written.
    pub(crate) fn nominal(config: &AudioTrackConfig) -> Self {
        Self {
            // 6144 bits per channel is the AAC decoder input buffer size.
            buffer_size: 768 * u32::from(config.channels),
            max_bitrate: config.bitrate,
            avg_bitrate: config.bitrate,
        }
    }

    /// Measured figures: largest sample, peak bitrate over any one-second
    /// window, and the mean bitrate.
    pub(crate) fn measured(config: &AudioTrackConfig, sizes: &[u32]) -> Self {
        let spf = u64::from(config.samples_per_frame.max(1));
        let rate = u64::from(config.sample_rate);
        let window = usize::try_from(rate.div_ceil(spf).max(1)).unwrap_or(1);
        let mut peak = 0u64;
        let mut sum = 0u64;
        for (i, size) in sizes.iter().enumerate() {
            sum += u64::from(*size);
            if i >= window
                && let Some(old) = sizes.get(i - window)
            {
                sum -= u64::from(*old);
            }
            peak = peak.max(sum);
        }
        let window_samples = spf * u64::try_from(window.min(sizes.len().max(1))).unwrap_or(1);
        let max_bitrate = peak * 8 * rate / window_samples;
        let total: u64 = sizes.iter().map(|s| u64::from(*s)).sum();
        let total_samples = spf * u64::try_from(sizes.len().max(1)).unwrap_or(1);
        let avg_bitrate = total * 8 * rate / total_samples;
        Self {
            buffer_size: sizes.iter().copied().max().unwrap_or(0),
            max_bitrate: u32::try_from(max_bitrate).unwrap_or(u32::MAX),
            avg_bitrate: u32::try_from(avg_bitrate).unwrap_or(u32::MAX),
        }
    }
}

fn descriptor(b: &mut BoxBuf, tag: u8, body: &[u8]) -> Result<(), Error> {
    let len = u32::try_from(body.len()).map_err(|_| Error::Overflow("esds descriptor"))?;
    if len >= 1 << 28 {
        return Err(Error::Overflow("esds descriptor"));
    }
    b.u8(tag);
    // Four-byte length form, as most muxers write it.
    for shift in [21u32, 14, 7] {
        b.u8(u8::try_from((len >> shift) & 0x7F).unwrap_or(0) | 0x80);
    }
    b.u8(u8::try_from(len & 0x7F).unwrap_or(0));
    b.bytes(body);
    Ok(())
}

/// Writes the `esds` box (ISO/IEC 14496-14).
pub(crate) fn write_esds(b: &mut BoxBuf, asc: &[u8], rates: AacRates) -> Result<(), Error> {
    // DecoderConfigDescriptor body.
    let mut dcd = BoxBuf::new();
    dcd.u8(0x40); // objectTypeIndication: MPEG-4 Audio
    dcd.u8((0x05 << 2) | 1); // streamType audio, upStream 0, reserved 1
    let buffer = rates.buffer_size.min(0x00FF_FFFF);
    dcd.u8(u8::try_from(buffer >> 16).unwrap_or(0));
    dcd.u16(u16::try_from(buffer & 0xFFFF).unwrap_or(0));
    dcd.u32(rates.max_bitrate);
    dcd.u32(rates.avg_bitrate);
    descriptor(&mut dcd, 0x05, asc)?;

    let mut es = BoxBuf::new();
    es.u16(0); // ES_ID: 0 when stored in a file (ISO/IEC 14496-14 3.1.2)
    es.u8(0); // no stream dependence, URL or OCR
    descriptor(&mut es, 0x04, dcd.as_slice())?;
    descriptor(&mut es, 0x06, &[0x02])?; // SLConfigDescriptor: predefined MP4

    b.begin_full(b"esds", 0, 0);
    descriptor(b, 0x03, es.as_slice())?;
    b.end()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn config(asc: &[u8]) -> AudioTrackConfig {
        AudioTrackConfig {
            sample_rate: 48_000,
            channels: 2,
            samples_per_frame: 1024,
            encoder_delay: 1024,
            bitrate: 160_000,
            codec: AudioCodec::AacLc {
                audio_specific_config: Arc::from(asc),
            },
        }
    }

    #[test]
    fn accepts_lc_48k_stereo() {
        assert!(checked_asc(&config(&[0x11, 0x90])).is_ok());
    }

    #[test]
    fn rejects_mismatches() {
        assert!(checked_asc(&config(&[0x12, 0x10])).is_err()); // 44.1 kHz
        assert!(checked_asc(&config(&[0x11, 0x88])).is_err()); // mono
        assert!(checked_asc(&config(&[0x29, 0x90])).is_err()); // HE-AAC
        assert!(checked_asc(&config(&[0x11])).is_err());
    }

    #[test]
    fn measured_rates() {
        let cfg = config(&[0x11, 0x90]);
        let sizes = vec![500u32; 470];
        let r = AacRates::measured(&cfg, &sizes);
        assert_eq!(r.buffer_size, 500);
        // 500 bytes per 1024 samples at 48 kHz = 187.5 kbit/s.
        assert_eq!(r.avg_bitrate, 187_500);
        assert_eq!(r.max_bitrate, 187_500);
    }
}
