//! H.264 for the MP4 writer: Annex B access units become `avc1` samples and
//! the stream's parameter sets become the `avcC` record.
//!
//! Only [`VideoReplacement`](crate::VideoReplacement) writes H.264, for
//! copies made for services that take no AV1. Clips and recordings are AV1.

use crate::Error;

const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
const NAL_END_OF_SEQUENCE: u8 = 10;
const NAL_END_OF_STREAM: u8 = 11;
const NAL_FILLER: u8 = 12;

/// Profiles whose `avcC` record ends with the chroma format and bit depths.
const HIGH_PROFILES: [u8; 4] = [100, 110, 122, 144];

/// The NAL units of an Annex B byte stream, without their start codes and
/// without the zero bytes that may follow a unit.
pub(crate) fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = data;
    std::iter::from_fn(move || {
        loop {
            let start = rest.windows(3).position(|w| w == [0, 0, 1])? + 3;
            let body = rest.get(start..)?;
            let end = body
                .windows(3)
                .position(|w| w == [0, 0, 1])
                .unwrap_or(body.len());
            let (unit, after) = body.split_at(end);
            rest = after;
            let len = unit
                .iter()
                .rposition(|b| *b != 0)
                .map_or(0, |last| last + 1);
            if let Some(unit) = unit.get(..len)
                && !unit.is_empty()
            {
                return Some(unit);
            }
        }
    })
}

/// The SPS and PPS of a stream, as found in its first key frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParameterSets {
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl ParameterSets {
    /// The body of the `avcC` box, with four-byte NAL lengths. The stream
    /// must be 8-bit 4:2:0, which is all this program encodes.
    pub(crate) fn avcc_record(&self) -> Result<Vec<u8>, Error> {
        let &[_, profile, compatibility, level, ..] = self.sps.as_slice() else {
            return Err(Error::H264("the SPS is too short"));
        };
        let length = |set: &[u8]| {
            u16::try_from(set.len()).map_err(|_| Error::H264("a parameter set is too long"))
        };
        let mut out = Vec::with_capacity(self.sps.len() + self.pps.len() + 16);
        out.extend([1, profile, compatibility, level]);
        out.push(0xFC | 3); // lengthSizeMinusOne
        out.push(0xE0 | 1); // one SPS
        out.extend(length(&self.sps)?.to_be_bytes());
        out.extend(&self.sps);
        out.push(1); // one PPS
        out.extend(length(&self.pps)?.to_be_bytes());
        out.extend(&self.pps);
        if HIGH_PROFILES.contains(&profile) {
            out.push(0xFC | 1); // chroma_format_idc: 4:2:0
            out.push(0xF8); // bit_depth_luma_minus8: 0
            out.push(0xF8); // bit_depth_chroma_minus8: 0
            out.push(0); // no SPS extensions
        }
        Ok(out)
    }
}

/// Appends the sample of one access unit to `out`: every NAL unit that
/// belongs in an `avc1` sample, each behind its four-byte length. Parameter
/// sets, access unit delimiters, filler and end markers are left out; the
/// parameter sets live in the `avcC` record.
///
/// Returns the SPS and PPS the unit carries, if it carries both.
///
/// # Errors
/// [`Error::H264`] if the unit holds nothing to store, or carries a
/// parameter set that differs from `known` (one record describes the file).
pub(crate) fn append_sample(
    unit: &[u8],
    known: Option<&ParameterSets>,
    out: &mut Vec<u8>,
) -> Result<Option<ParameterSets>, Error> {
    let before = out.len();
    let (mut sps, mut pps) = (None, None);
    for nal in nal_units(unit) {
        let Some(header) = nal.first() else {
            continue;
        };
        match header & 0x1F {
            NAL_SPS => sps = Some(nal),
            NAL_PPS => pps = Some(nal),
            NAL_AUD | NAL_END_OF_SEQUENCE | NAL_END_OF_STREAM | NAL_FILLER => {}
            _ => {
                let len =
                    u32::try_from(nal.len()).map_err(|_| Error::Overflow("NAL unit length"))?;
                out.extend(len.to_be_bytes());
                out.extend(nal);
            }
        }
    }
    if out.len() == before {
        return Err(Error::H264("access unit contains no picture data"));
    }
    if let Some(known) = known
        && (sps.is_some_and(|s| s != known.sps) || pps.is_some_and(|p| p != known.pps))
    {
        out.truncate(before);
        return Err(Error::H264("the parameter sets change within the stream"));
    }
    Ok(sps.zip(pps).map(|(sps, pps)| ParameterSets {
        sps: sps.to_vec(),
        pps: pps.to_vec(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 6] = [0x67, 0x64, 0x00, 0x2A, 0xAC, 0x2B];
    const PPS: [u8; 3] = [0x68, 0xEE, 0x3C];
    const IDR: [u8; 5] = [0x65, 0x88, 0x84, 0x00, 0x21];
    const INTER: [u8; 3] = [0x41, 0x9A, 0x21];

    /// `units` behind start codes: four bytes for the first, three after.
    fn annex_b(units: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, unit) in units.iter().enumerate() {
            out.extend(if i == 0 {
                &[0u8, 0, 0, 1][..]
            } else {
                &[0, 0, 1]
            });
            out.extend(*unit);
        }
        out
    }

    #[test]
    fn nal_units_are_split_at_start_codes() {
        let data = annex_b(&[&SPS, &PPS, &IDR]);
        let units: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(units, [&SPS[..], &PPS, &IDR]);
        // Zero bytes before a four-byte start code and at the end belong to no unit.
        let padded = [
            &[0u8, 0, 0, 1][..],
            &INTER,
            &[0, 0, 0, 0, 1],
            &INTER,
            &[0, 0],
        ]
        .concat();
        let units: Vec<&[u8]> = nal_units(&padded).collect();
        assert_eq!(units, [&INTER[..], &INTER]);
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
    }

    #[test]
    fn a_key_frame_gives_its_parameter_sets_and_a_length_prefixed_sample() {
        let aud = [0x09, 0x10];
        let unit = annex_b(&[&aud, &SPS, &PPS, &IDR]);
        let mut sample = Vec::new();
        let sets = append_sample(&unit, None, &mut sample).unwrap().unwrap();
        assert_eq!(sample, [&[0u8, 0, 0, 5][..], &IDR].concat());
        assert_eq!(
            sets.avcc_record().unwrap(),
            [
                &[1u8, 0x64, 0x00, 0x2A, 0xFF, 0xE1, 0, 6][..],
                &SPS,
                &[1, 0, 3],
                &PPS,
                &[0xFD, 0xF8, 0xF8, 0]
            ]
            .concat()
        );

        // An inter frame carries none; the sample is appended to what is there.
        let none = append_sample(&annex_b(&[&INTER]), Some(&sets), &mut sample).unwrap();
        assert_eq!(none, None);
        assert_eq!(sample.len(), 4 + IDR.len() + 4 + INTER.len());
        // The same sets again are fine, other ones are not.
        assert!(append_sample(&unit, Some(&sets), &mut sample).is_ok());
        let other = annex_b(&[&[0x67, 0x64, 0x00, 0x28], &PPS, &IDR]);
        assert!(matches!(
            append_sample(&other, Some(&sets), &mut sample),
            Err(Error::H264(_))
        ));
    }

    #[test]
    fn a_unit_without_a_picture_is_refused() {
        let mut sample = Vec::new();
        for unit in [
            annex_b(&[&SPS, &PPS]),
            annex_b(&[&[0x0C, 0xFF]]),
            Vec::new(),
        ] {
            assert!(matches!(
                append_sample(&unit, None, &mut sample),
                Err(Error::H264(_))
            ));
        }
        assert!(sample.is_empty());
    }

    #[test]
    fn a_baseline_record_has_no_high_profile_tail() {
        let sets = ParameterSets {
            sps: vec![0x67, 0x42, 0xC0, 0x1F],
            pps: PPS.to_vec(),
        };
        let record = sets.avcc_record().unwrap();
        assert_eq!(record.len(), 6 + 2 + 4 + 1 + 2 + 3);
        let short = ParameterSets {
            sps: vec![0x67, 0x42],
            pps: PPS.to_vec(),
        };
        assert!(matches!(short.avcc_record(), Err(Error::H264(_))));
    }
}
