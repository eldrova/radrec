//! AV1 low-overhead bitstream handling: OBU walking, sample conversion for
//! ISOBMFF and sequence header parsing for the `av1C` box.

use std::ops::Range;

use crate::Error;

pub(crate) const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_TILE_LIST: u8 = 8;

/// One OBU inside a buffer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Obu<'a> {
    pub obu_type: u8,
    /// The 1- or 2-byte OBU header (with the extension byte, if any).
    pub header: &'a [u8],
    pub payload: &'a [u8],
    /// Byte range of the whole OBU (header, size field, payload).
    pub start: usize,
    pub end: usize,
    pub has_size_field: bool,
}

/// Iterates over the OBUs of a low-overhead bitstream buffer.
#[derive(Debug)]
pub(crate) struct Obus<'a> {
    data: &'a [u8],
    pos: usize,
}

pub(crate) fn obus(data: &[u8]) -> Obus<'_> {
    Obus { data, pos: 0 }
}

impl<'a> Iterator for Obus<'a> {
    type Item = Result<Obu<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.data.len() {
            return None;
        }
        let result = self.parse_one();
        if result.is_err() {
            // Stop after the first error.
            self.pos = self.data.len();
        }
        Some(result)
    }
}

impl<'a> Obus<'a> {
    fn parse_one(&mut self) -> Result<Obu<'a>, Error> {
        let start = self.pos;
        let first = *self
            .data
            .get(start)
            .ok_or(Error::Av1("truncated OBU header"))?;
        if first & 0x80 != 0 {
            return Err(Error::Av1("OBU forbidden bit is set"));
        }
        let obu_type = (first >> 3) & 0x0F;
        let has_extension = first & 0x04 != 0;
        let has_size_field = first & 0x02 != 0;
        let header_len = if has_extension { 2 } else { 1 };
        let header = self
            .data
            .get(start..start + header_len)
            .ok_or(Error::Av1("truncated OBU header"))?;
        let mut pos = start + header_len;
        let payload_len = if has_size_field {
            let rest = self.data.get(pos..).ok_or(Error::Av1("truncated OBU"))?;
            let (size, used) = read_leb128(rest)?;
            pos += used;
            usize::try_from(size).map_err(|_| Error::Av1("OBU size too large"))?
        } else {
            // Without a size field the OBU extends to the end of the buffer.
            self.data.len() - pos
        };
        let end = pos
            .checked_add(payload_len)
            .ok_or(Error::Av1("OBU size too large"))?;
        let payload = self
            .data
            .get(pos..end)
            .ok_or(Error::Av1("OBU size exceeds the packet"))?;
        self.pos = end;
        Ok(Obu {
            obu_type,
            header,
            payload,
            start,
            end,
            has_size_field,
        })
    }
}

/// Reads an unsigned LEB128 value as AV1 defines it (at most 8 bytes, value
/// below 2^32). Returns the value and the number of bytes used.
pub(crate) fn read_leb128(data: &[u8]) -> Result<(u64, usize), Error> {
    let mut value = 0u64;
    for (i, byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            if value > u64::from(u32::MAX) {
                return Err(Error::Av1("leb128 value too large"));
            }
            return Ok((value, i + 1));
        }
    }
    Err(Error::Av1("truncated or overlong leb128"))
}

pub(crate) fn write_leb128(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = u8::try_from(value & 0x7F).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Appends `obu` to `out` with `obu_has_size_field` set.
fn write_obu_with_size(out: &mut Vec<u8>, obu: &Obu<'_>) {
    let mut header = obu.header.iter().copied();
    if let Some(first) = header.next() {
        out.push(first | 0x02);
    }
    out.extend(header);
    write_leb128(out, len64(obu.payload.len()));
    out.extend_from_slice(obu.payload);
}

fn len64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// The bytes of one ISOBMFF AV1 sample derived from a temporal unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SampleData {
    /// A contiguous sub-range of the packet payload (the common case: at most
    /// a leading temporal delimiter is dropped, nothing is copied).
    Range(Range<usize>),
    /// Rebuilt bytes, when OBUs had to be dropped from the middle or size
    /// fields had to be added.
    Owned(Vec<u8>),
}

impl SampleData {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Range(r) => r.len(),
            Self::Owned(v) => v.len(),
        }
    }

    pub(crate) fn bytes<'a>(&'a self, payload: &'a [u8]) -> Result<&'a [u8], Error> {
        match self {
            Self::Range(r) => payload
                .get(r.clone())
                .ok_or(Error::Internal("sample range outside packet")),
            Self::Owned(v) => Ok(v),
        }
    }
}

/// Converts one temporal unit to an ISOBMFF sample: temporal delimiter and
/// tile list OBUs are removed, every other OBU is kept in order, and an OBU
/// without a size field (only possible as the last OBU of a buffer) gets one.
///
/// A temporal unit that holds nothing to store (only a temporal delimiter,
/// or no bytes at all) is `Ok(None)`: it carries no frame, so leaving it out
/// loses nothing and breaks no reference.
///
/// # Errors
/// [`Error::Av1`] if the OBU structure is broken.
pub(crate) fn convert_temporal_unit(data: &[u8]) -> Result<Option<SampleData>, Error> {
    let mut kept: Option<Range<usize>> = None;
    let mut contiguous = true;
    let mut needs_rewrite = false;
    for obu in obus(data) {
        let obu = obu?;
        if obu.obu_type == OBU_TEMPORAL_DELIMITER || obu.obu_type == OBU_TILE_LIST {
            continue;
        }
        if !obu.has_size_field {
            needs_rewrite = true;
        }
        kept = match kept {
            None => Some(obu.start..obu.end),
            Some(r) => {
                if r.end != obu.start {
                    contiguous = false;
                }
                Some(r.start..obu.end)
            }
        };
    }
    let Some(range) = kept else {
        return Ok(None);
    };
    if contiguous && !needs_rewrite {
        return Ok(Some(SampleData::Range(range)));
    }
    let mut out = Vec::with_capacity(data.len() + 8);
    for obu in obus(data) {
        let obu = obu?;
        if obu.obu_type == OBU_TEMPORAL_DELIMITER || obu.obu_type == OBU_TILE_LIST {
            continue;
        }
        write_obu_with_size(&mut out, &obu);
    }
    Ok(Some(SampleData::Owned(out)))
}

/// Whether `data` has the shape of a sample this crate wrote: a whole number
/// of OBUs, each with a size field and a type that belongs in a sample, and
/// at least one of them carrying a frame. Used to tell a fragment that
/// reached the disk from one whose bytes were lost in a power cut (those
/// read back as zeros, and a zero byte is not a valid start of such an OBU).
pub(crate) fn is_stored_sample(data: &[u8]) -> bool {
    const OBU_FRAME_HEADER: u8 = 3;
    const OBU_TILE_GROUP: u8 = 4;
    const OBU_METADATA: u8 = 5;
    const OBU_FRAME: u8 = 6;
    const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
    const OBU_PADDING: u8 = 15;
    let mut has_frame = false;
    for obu in obus(data) {
        let Ok(obu) = obu else {
            return false;
        };
        if !obu.has_size_field {
            return false;
        }
        match obu.obu_type {
            OBU_FRAME | OBU_FRAME_HEADER => has_frame = true,
            OBU_SEQUENCE_HEADER
            | OBU_TILE_GROUP
            | OBU_METADATA
            | OBU_REDUNDANT_FRAME_HEADER
            | OBU_PADDING => {}
            _ => return false,
        }
    }
    has_frame
}

/// The fields of an AV1 sequence header that the container needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SequenceHeader {
    /// The sequence header OBU with its size field, for `configOBUs`.
    pub obu: Vec<u8>,
    pub profile: u8,
    pub level_idx_0: u8,
    pub tier_0: u8,
    pub bit_depth: u8,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub max_width: u32,
    pub max_height: u32,
    /// `(primaries, transfer, matrix)` if the header describes colour.
    pub color_description: Option<(u8, u8, u8)>,
    pub full_range: bool,
}

impl SequenceHeader {
    /// Finds and parses the sequence header OBU in `data` (other OBUs such
    /// as temporal delimiters are skipped).
    pub(crate) fn parse(data: &[u8]) -> Result<Self, Error> {
        let obu = obus(data)
            .find(|o| {
                o.as_ref()
                    .map_or(true, |o| o.obu_type == OBU_SEQUENCE_HEADER)
            })
            .ok_or(Error::Av1("no sequence header OBU in the codec config"))??;
        let mut bytes = Vec::with_capacity(obu.end - obu.start + 4);
        write_obu_with_size(&mut bytes, &obu);
        parse_fields(obu.payload, bytes)
    }

    /// The `av1C` box payload (AV1CodecConfigurationRecord).
    pub(crate) fn av1c_record(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.obu.len());
        out.push(0x81); // marker = 1, version = 1
        out.push((self.profile << 5) | (self.level_idx_0 & 0x1F));
        let high_bitdepth = u8::from(self.bit_depth > 8);
        let twelve_bit = u8::from(self.bit_depth == 12);
        out.push(
            (self.tier_0 << 7)
                | (high_bitdepth << 6)
                | (twelve_bit << 5)
                | (u8::from(self.monochrome) << 4)
                | (u8::from(self.subsampling_x) << 3)
                | (u8::from(self.subsampling_y) << 2)
                | (self.chroma_sample_position & 0x03),
        );
        out.push(0); // no initial_presentation_delay
        out.extend_from_slice(&self.obu);
        out
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Result<u32, Error> {
        let byte = self
            .data
            .get(self.bit / 8)
            .ok_or(Error::Av1("sequence header is truncated"))?;
        let value = (byte >> (7 - (self.bit % 8))) & 1;
        self.bit += 1;
        Ok(u32::from(value))
    }

    fn flag(&mut self) -> Result<bool, Error> {
        Ok(self.bit()? == 1)
    }

    fn bits(&mut self, n: u32) -> Result<u32, Error> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }

    fn bits_u8(&mut self, n: u32) -> Result<u8, Error> {
        u8::try_from(self.bits(n)?).map_err(|_| Error::Internal("bit field wider than u8"))
    }

    fn skip(&mut self, n: u32) -> Result<(), Error> {
        for _ in 0..n {
            self.bit()?;
        }
        Ok(())
    }

    fn uvlc(&mut self) -> Result<(), Error> {
        let mut leading_zeros = 0u32;
        while !self.flag()? {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Ok(());
            }
        }
        self.skip(leading_zeros)
    }
}

/// Parses `sequence_header_obu()` (AV1 spec 5.5).
fn parse_fields(payload: &[u8], obu: Vec<u8>) -> Result<SequenceHeader, Error> {
    let mut r = BitReader {
        data: payload,
        bit: 0,
    };
    let profile = r.bits_u8(3)?;
    let _still_picture = r.flag()?;
    let reduced_still_picture_header = r.flag()?;
    let level_idx_0;
    let mut tier_0 = 0;
    if reduced_still_picture_header {
        level_idx_0 = r.bits_u8(5)?;
    } else {
        let timing_info_present = r.flag()?;
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length = 0;
        if timing_info_present {
            r.skip(32 + 32)?; // num_units_in_display_tick, time_scale
            if r.flag()? {
                r.uvlc()?; // num_ticks_per_picture_minus_1
            }
            decoder_model_info_present = r.flag()?;
            if decoder_model_info_present {
                buffer_delay_length = r.bits(5)? + 1;
                r.skip(32 + 5 + 5)?;
            }
        }
        let initial_display_delay_present = r.flag()?;
        let operating_points = r.bits(5)? + 1;
        let mut first: Option<(u8, u8)> = None;
        for _ in 0..operating_points {
            r.skip(12)?; // operating_point_idc
            let level = r.bits_u8(5)?;
            let tier = if level > 7 { r.bits_u8(1)? } else { 0 };
            if decoder_model_info_present && r.flag()? {
                r.skip(2 * buffer_delay_length + 1)?;
            }
            if initial_display_delay_present && r.flag()? {
                r.skip(4)?;
            }
            first.get_or_insert((level, tier));
        }
        let (level, tier) = first.ok_or(Error::Av1("no operating point"))?;
        level_idx_0 = level;
        tier_0 = tier;
    }
    let width_bits = r.bits(4)? + 1;
    let height_bits = r.bits(4)? + 1;
    let max_width = r.bits(width_bits)? + 1;
    let max_height = r.bits(height_bits)? + 1;
    if !reduced_still_picture_header && r.flag()? {
        r.skip(4 + 3)?; // frame id lengths
    }
    r.skip(3)?; // 128x128 superblock, filter intra, intra edge filter
    if !reduced_still_picture_header {
        r.skip(4)?; // interintra, masked compound, warped motion, dual filter
        let enable_order_hint = r.flag()?;
        if enable_order_hint {
            r.skip(2)?; // jnt_comp, ref_frame_mvs
        }
        let seq_force_screen_content_tools = if r.flag()? { 2 } else { r.bits(1)? };
        if seq_force_screen_content_tools > 0 && !r.flag()? {
            r.skip(1)?; // seq_force_integer_mv
        }
        if enable_order_hint {
            r.skip(3)?; // order_hint_bits_minus_1
        }
    }
    r.skip(3)?; // superres, cdef, restoration

    // color_config()
    let high_bitdepth = r.flag()?;
    let bit_depth = if profile == 2 && high_bitdepth {
        if r.flag()? { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    let monochrome = if profile == 1 { false } else { r.flag()? };
    let color_description = if r.flag()? {
        Some((r.bits_u8(8)?, r.bits_u8(8)?, r.bits_u8(8)?))
    } else {
        None
    };
    let (full_range, subsampling_x, subsampling_y, chroma_sample_position);
    if monochrome {
        full_range = r.flag()?;
        subsampling_x = true;
        subsampling_y = true;
        chroma_sample_position = 0;
    } else if color_description == Some((1, 13, 0)) {
        // sRGB: 4:4:4, full range.
        full_range = true;
        subsampling_x = false;
        subsampling_y = false;
        chroma_sample_position = 0;
    } else {
        full_range = r.flag()?;
        match profile {
            0 => {
                subsampling_x = true;
                subsampling_y = true;
            }
            1 => {
                subsampling_x = false;
                subsampling_y = false;
            }
            _ => {
                if bit_depth == 12 {
                    subsampling_x = r.flag()?;
                    subsampling_y = subsampling_x && r.flag()?;
                } else {
                    subsampling_x = true;
                    subsampling_y = false;
                }
            }
        }
        chroma_sample_position = if subsampling_x && subsampling_y {
            r.bits_u8(2)?
        } else {
            0
        };
    }
    Ok(SequenceHeader {
        obu,
        profile,
        level_idx_0,
        tier_0,
        bit_depth,
        monochrome,
        subsampling_x,
        subsampling_y,
        chroma_sample_position,
        max_width,
        max_height,
        color_description,
        full_range,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Sequence header from libaom (Main profile, 8-bit 4:2:0, level 4.0),
    // preceded by a temporal delimiter.
    /// A temporal unit that must hold a frame.
    fn convert_sample(data: &[u8]) -> Result<SampleData, Error> {
        convert_temporal_unit(data)?.ok_or(Error::Av1("temporal unit contains no frame data"))
    }

    fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![(obu_type << 3) | 0x02];
        write_leb128(&mut v, payload.len() as u64);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn leb128_round_trip() {
        for value in [
            0u64,
            1,
            127,
            128,
            300,
            16_383,
            16_384,
            1 << 28,
            u64::from(u32::MAX),
        ] {
            let mut v = Vec::new();
            write_leb128(&mut v, value);
            assert_eq!(read_leb128(&v).unwrap(), (value, v.len()));
        }
        assert!(read_leb128(&[0x80, 0x80]).is_err());
    }

    #[test]
    fn strips_leading_delimiter_without_copying() {
        let mut tu = obu(OBU_TEMPORAL_DELIMITER, &[]);
        let frame = obu(6, &[1, 2, 3, 4]);
        tu.extend_from_slice(&frame);
        let s = convert_sample(&tu).unwrap();
        assert_eq!(s, SampleData::Range(2..2 + frame.len()));
        assert_eq!(s.bytes(&tu).unwrap(), &frame[..]);
    }

    #[test]
    fn keeps_stream_without_delimiter_unchanged() {
        let mut tu = obu(OBU_SEQUENCE_HEADER, &[0, 0, 0]);
        tu.extend_from_slice(&obu(6, &[9; 300]));
        assert_eq!(convert_sample(&tu).unwrap(), SampleData::Range(0..tu.len()));
    }

    #[test]
    fn removes_delimiter_in_the_middle() {
        let a = obu(OBU_SEQUENCE_HEADER, &[7, 7]);
        let b = obu(6, &[1, 2]);
        let tu = [a.clone(), obu(OBU_TEMPORAL_DELIMITER, &[]), b.clone()].concat();
        let s = convert_sample(&tu).unwrap();
        assert_eq!(s.bytes(&tu).unwrap(), &[a, b].concat()[..]);
    }

    #[test]
    fn adds_missing_size_field() {
        let mut tu = obu(OBU_TEMPORAL_DELIMITER, &[]);
        tu.push(6 << 3); // OBU_FRAME without size field
        tu.extend_from_slice(&[5, 6, 7]);
        let s = convert_sample(&tu).unwrap();
        assert_eq!(s.bytes(&tu).unwrap(), &obu(6, &[5, 6, 7])[..]);
    }

    #[test]
    fn rejects_broken_obus() {
        assert!(convert_sample(&[0x32, 0x05, 1, 2]).is_err()); // size past end
        assert!(convert_sample(&[0x80]).is_err()); // forbidden bit
        assert!(convert_sample(&obu(OBU_TEMPORAL_DELIMITER, &[])).is_err()); // empty
        assert!(convert_sample(&[]).is_err());
    }

    #[test]
    fn empty_temporal_unit_is_not_an_error_for_the_recorder() {
        let td = obu(OBU_TEMPORAL_DELIMITER, &[]);
        assert_eq!(convert_temporal_unit(&td).unwrap(), None);
        assert_eq!(convert_temporal_unit(&[]).unwrap(), None);
        assert!(convert_temporal_unit(&[0x32, 0x05, 1, 2]).is_err());
        let frame = obu(6, &[1, 2, 3]);
        assert!(convert_temporal_unit(&frame).unwrap().is_some());
    }

    #[test]
    fn stored_sample_shape() {
        let key = [obu(OBU_SEQUENCE_HEADER, &[7, 7]), obu(6, &[1, 2, 0, 0])].concat();
        assert!(is_stored_sample(&key));
        assert!(is_stored_sample(&obu(6, &[9; 300])));
        assert!(is_stored_sample(&[obu(3, &[1]), obu(4, &[2, 3])].concat()));
        // Zeros where the data should be (lost in a power cut).
        assert!(!is_stored_sample(&[0u8; 64]));
        assert!(!is_stored_sample(&[]));
        // A frame followed by zeros.
        let mut torn = obu(6, &[1, 2, 3]);
        torn.extend_from_slice(&[0u8; 16]);
        assert!(!is_stored_sample(&torn));
        // Truncated payload, a temporal delimiter, no frame at all.
        assert!(!is_stored_sample(&[0x32, 0x05, 1, 2]));
        assert!(!is_stored_sample(
            &[obu(OBU_TEMPORAL_DELIMITER, &[]), obu(6, &[1])].concat()
        ));
        assert!(!is_stored_sample(&obu(OBU_SEQUENCE_HEADER, &[7, 7])));
    }

    #[test]
    fn parses_reduced_still_picture_header() {
        // profile 0, still, reduced, level 8 (4.0), then frame size bits.
        // Build the bits by hand.
        let mut bits = Vec::new();
        let mut push = |v: u32, n: u32| {
            for i in (0..n).rev() {
                bits.push((v >> i) & 1);
            }
        };
        push(0, 3); // profile
        push(1, 1); // still
        push(1, 1); // reduced
        push(8, 5); // level
        push(11, 4); // width bits - 1
        push(10, 4); // height bits - 1
        push(2559, 12);
        push(1439, 11);
        push(0, 3); // sb, filter intra, edge
        push(0, 3); // superres, cdef, restoration
        push(0, 1); // high bitdepth
        push(0, 1); // mono
        push(1, 1); // color description
        push(1, 8);
        push(1, 8);
        push(1, 8);
        push(0, 1); // limited range
        push(0, 2); // csp
        push(0, 1); // separate uv
        push(0, 1); // film grain
        let mut payload = vec![0u8; bits.len().div_ceil(8)];
        for (i, b) in bits.iter().enumerate() {
            payload[i / 8] |= u8::try_from(*b).unwrap() << (7 - i % 8);
        }
        let data = [
            obu(OBU_TEMPORAL_DELIMITER, &[]),
            obu(OBU_SEQUENCE_HEADER, &payload),
        ]
        .concat();
        let sh = SequenceHeader::parse(&data).unwrap();
        assert_eq!(sh.level_idx_0, 8);
        assert_eq!((sh.max_width, sh.max_height), (2560, 1440));
        assert_eq!(sh.color_description, Some((1, 1, 1)));
        assert!(!sh.full_range);
        assert_eq!(sh.bit_depth, 8);
        assert!(sh.subsampling_x && sh.subsampling_y);
        assert_eq!(sh.obu, obu(OBU_SEQUENCE_HEADER, &payload));
        let rec = sh.av1c_record();
        assert_eq!(&rec[..4], &[0x81, 0x08, 0x0C, 0x00]);
    }
}
