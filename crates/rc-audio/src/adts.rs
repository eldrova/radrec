//! AudioSpecificConfig parsing and ADTS framing (for `.aac` dumps).

use crate::Error;

/// The fields of an MPEG-4 AudioSpecificConfig that ADTS needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AscInfo {
    /// Audio object type (2 = AAC-LC).
    pub object_type: u8,
    pub sampling_frequency_index: u8,
    pub channel_configuration: u8,
}

const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

impl AscInfo {
    /// Parses the first two bytes of an AudioSpecificConfig.
    pub fn parse(asc: &[u8]) -> Result<Self, Error> {
        let (Some(&b0), Some(&b1)) = (asc.first(), asc.get(1)) else {
            return Err(Error::BadAudioSpecificConfig);
        };
        let object_type = b0 >> 3;
        let sampling_frequency_index = ((b0 & 0x07) << 1) | (b1 >> 7);
        let channel_configuration = (b1 >> 3) & 0x0F;
        if object_type == 31 || sampling_frequency_index == 15 {
            return Err(Error::BadAudioSpecificConfig);
        }
        Ok(Self {
            object_type,
            sampling_frequency_index,
            channel_configuration,
        })
    }

    /// Sample rate signalled by the frequency index.
    #[must_use]
    pub fn sample_rate(&self) -> Option<u32> {
        SAMPLE_RATES
            .get(usize::from(self.sampling_frequency_index))
            .copied()
    }

    /// The 7-byte ADTS header (no CRC) for one raw AAC frame of
    /// `payload_len` bytes.
    pub fn adts_header(&self, payload_len: usize) -> Result<[u8; 7], Error> {
        let len = payload_len + 7;
        if len >= 1 << 13 || self.object_type == 0 || self.object_type > 4 {
            return Err(Error::BadAudioSpecificConfig);
        }
        let len = u16::try_from(len).map_err(|_| Error::BadAudioSpecificConfig)?;
        let profile = self.object_type - 1;
        let [len_hi, len_lo] = len.to_be_bytes();
        Ok([
            0xFF,
            0xF1, // MPEG-4, layer 0, no CRC
            (profile << 6)
                | (self.sampling_frequency_index << 2)
                | (self.channel_configuration >> 2),
            ((self.channel_configuration & 3) << 6) | ((len_hi >> 3) & 0x03),
            (len_hi << 5) | (len_lo >> 3),
            ((len_lo & 0x07) << 5) | 0x1F,
            0xFC,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lc_48k_stereo() {
        let a = AscInfo::parse(&[0x11, 0x90]).unwrap();
        assert_eq!(a.object_type, 2);
        assert_eq!(a.sampling_frequency_index, 3);
        assert_eq!(a.channel_configuration, 2);
        assert_eq!(a.sample_rate(), Some(48_000));
    }

    #[test]
    fn adts_header_matches_reference() {
        // Reference produced by ffmpeg for a 371-byte LC 48k stereo frame.
        let a = AscInfo::parse(&[0x11, 0x90]).unwrap();
        let h = a.adts_header(371 - 7).unwrap();
        assert_eq!(h, [0xFF, 0xF1, 0x4C, 0x80, 0x2E, 0x7F, 0xFC]);
    }

    #[test]
    fn rejects_short_config() {
        assert!(AscInfo::parse(&[0x11]).is_err());
    }
}
