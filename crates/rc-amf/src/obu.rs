//! A minimal AV1 OBU reader.
//!
//! The encoder wrapper uses it to classify every temporal unit AMF emits
//! (is it a real key frame with a sequence header?) instead of trusting a
//! driver-reported frame type alone, and the tools use it to document what
//! bytes AMF produces. It reads OBU headers and the first four bits of a
//! frame header; it is not a bitstream parser.

use core::fmt;

use crate::error::Error;

/// `obu_type` (AV1 specification, section 6.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObuType {
    SequenceHeader,
    TemporalDelimiter,
    FrameHeader,
    TileGroup,
    Metadata,
    /// A frame header and its tile group in one OBU.
    Frame,
    RedundantFrameHeader,
    TileList,
    Padding,
    Reserved(u8),
}

impl ObuType {
    const fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::SequenceHeader,
            2 => Self::TemporalDelimiter,
            3 => Self::FrameHeader,
            4 => Self::TileGroup,
            5 => Self::Metadata,
            6 => Self::Frame,
            7 => Self::RedundantFrameHeader,
            8 => Self::TileList,
            15 => Self::Padding,
            other => Self::Reserved(other),
        }
    }
}

/// `frame_type` (AV1 specification, section 6.8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    Key,
    Inter,
    IntraOnly,
    Switch,
}

/// One OBU inside a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obu<'a> {
    pub obu_type: ObuType,
    /// `obu_has_size_field`. MP4 (`av01`) requires it on every OBU.
    pub has_size_field: bool,
    pub has_extension: bool,
    /// The OBU without its header and size field.
    pub payload: &'a [u8],
    /// The whole OBU: header, size field and payload.
    pub bytes: &'a [u8],
}

/// The start of a frame header: what kind of frame, and is it output?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeaderStart {
    /// `show_existing_frame`: output a previously decoded frame; no new
    /// frame is coded.
    pub show_existing_frame: bool,
    /// `None` when `show_existing_frame` is set.
    pub frame_type: Option<FrameType>,
    /// `show_frame`: the coded frame is output immediately.
    pub show_frame: bool,
}

impl<'a> Obu<'a> {
    /// For `Frame` and `FrameHeader` OBUs: the first fields of the frame
    /// header. Valid for streams whose sequence header has
    /// `reduced_still_picture_header == 0` (checked once at encoder start by
    /// [`SequenceHeaderStart`]).
    #[must_use]
    pub fn frame_header_start(&self) -> Option<FrameHeaderStart> {
        if !matches!(self.obu_type, ObuType::Frame | ObuType::FrameHeader) {
            return None;
        }
        let first = *self.payload.first()?;
        let show_existing_frame = first & 0x80 != 0;
        if show_existing_frame {
            return Some(FrameHeaderStart {
                show_existing_frame,
                frame_type: None,
                show_frame: true,
            });
        }
        let frame_type = match (first >> 5) & 0x3 {
            0 => FrameType::Key,
            1 => FrameType::Inter,
            2 => FrameType::IntraOnly,
            _ => FrameType::Switch,
        };
        Some(FrameHeaderStart {
            show_existing_frame,
            frame_type: Some(frame_type),
            show_frame: first & 0x10 != 0,
        })
    }
}

/// Iterates over the OBUs of a buffer.
#[derive(Debug, Clone)]
pub struct ObuReader<'a> {
    rest: &'a [u8],
    failed: bool,
}

impl<'a> ObuReader<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            rest: data,
            failed: false,
        }
    }

    fn read(&mut self) -> Result<Obu<'a>, Error> {
        let malformed = Error::UnexpectedOutput;
        let whole = self.rest;
        let (&header, mut rest) = whole.split_first().ok_or(malformed("empty OBU header"))?;
        if header & 0x80 != 0 {
            return Err(malformed("OBU forbidden bit is set"));
        }
        let obu_type = ObuType::from_raw((header >> 3) & 0x0F);
        let has_extension = header & 0x04 != 0;
        let has_size_field = header & 0x02 != 0;
        if has_extension {
            rest = rest
                .split_first()
                .ok_or(malformed("truncated OBU extension header"))?
                .1;
        }
        let payload = if has_size_field {
            let (size, after_size) = read_leb128(rest).ok_or(malformed("bad OBU size field"))?;
            let size = usize::try_from(size).map_err(|_| malformed("OBU size overflows"))?;
            let (payload, after_payload) = after_size
                .split_at_checked(size)
                .ok_or(malformed("OBU size exceeds the buffer"))?;
            self.rest = after_payload;
            payload
        } else {
            // Without a size field the OBU runs to the end of the buffer.
            self.rest = &[];
            rest
        };
        let bytes = whole
            .get(..whole.len() - self.rest.len())
            .ok_or(malformed("OBU size exceeds the buffer"))?;
        Ok(Obu {
            obu_type,
            has_size_field,
            has_extension,
            payload,
            bytes,
        })
    }
}

impl<'a> Iterator for ObuReader<'a> {
    type Item = Result<Obu<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.rest.is_empty() {
            return None;
        }
        let item = self.read();
        self.failed = item.is_err();
        Some(item)
    }
}

/// The first sequence header OBU in `data`, whole (header, size field and
/// payload), or `None` if there is none.
pub fn sequence_header_obu(data: &[u8]) -> Result<Option<&[u8]>, Error> {
    for obu in ObuReader::new(data) {
        let obu = obu?;
        if obu.obu_type == ObuType::SequenceHeader {
            return Ok(Some(obu.bytes));
        }
    }
    Ok(None)
}

/// Reads an unsigned LEB128 value of at most 8 bytes (AV1 section 4.10.5).
fn read_leb128(data: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    for (index, &byte) in data.iter().enumerate().take(8) {
        value |= u64::from(byte & 0x7F) << (index * 7);
        if byte & 0x80 == 0 {
            return Some((value, data.get(index + 1..)?));
        }
    }
    None
}

/// The first fields of a sequence header OBU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceHeaderStart {
    /// `seq_profile`: 0 is Main.
    pub profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
}

impl SequenceHeaderStart {
    /// Finds the sequence header OBU in `data` (for example AMF's
    /// `Av1ExtraData`) and reads its first fields.
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        for obu in ObuReader::new(data) {
            let obu = obu?;
            if obu.obu_type == ObuType::SequenceHeader {
                let first = *obu
                    .payload
                    .first()
                    .ok_or(Error::UnexpectedOutput("empty sequence header OBU"))?;
                return Ok(Self {
                    profile: first >> 5,
                    still_picture: first & 0x10 != 0,
                    reduced_still_picture_header: first & 0x08 != 0,
                });
            }
        }
        Err(Error::UnexpectedOutput("no sequence header OBU found"))
    }
}

/// What one encoder output buffer contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TemporalUnitInfo {
    pub obu_count: u32,
    pub temporal_delimiters: u32,
    pub sequence_headers: u32,
    /// `Frame` and `FrameHeader` OBUs (coded frames and show-existing).
    pub frame_headers: u32,
    /// Frames that are output: `show_frame` or `show_existing_frame`.
    pub shown_frames: u32,
    /// Coded frames with `show_frame == 0` (output later).
    pub hidden_frames: u32,
    pub show_existing_frames: u32,
    /// The first frame header is a shown key frame.
    pub starts_with_shown_key_frame: bool,
    /// Every OBU carries `obu_has_size_field`.
    pub all_obus_have_size_fields: bool,
}

impl TemporalUnitInfo {
    /// Walks the OBUs of one output buffer.
    pub fn inspect(data: &[u8]) -> Result<Self, Error> {
        let mut info = Self {
            all_obus_have_size_fields: true,
            ..Self::default()
        };
        for obu in ObuReader::new(data) {
            let obu = obu?;
            info.obu_count += 1;
            info.all_obus_have_size_fields &= obu.has_size_field;
            match obu.obu_type {
                ObuType::TemporalDelimiter => info.temporal_delimiters += 1,
                ObuType::SequenceHeader => info.sequence_headers += 1,
                ObuType::Frame | ObuType::FrameHeader => {
                    let start = obu
                        .frame_header_start()
                        .ok_or(Error::UnexpectedOutput("empty frame header OBU"))?;
                    if info.frame_headers == 0 {
                        info.starts_with_shown_key_frame =
                            start.frame_type == Some(FrameType::Key) && start.show_frame;
                    }
                    info.frame_headers += 1;
                    if start.show_existing_frame {
                        info.show_existing_frames += 1;
                    }
                    if start.show_frame {
                        info.shown_frames += 1;
                    } else {
                        info.hidden_frames += 1;
                    }
                }
                _ => {}
            }
        }
        Ok(info)
    }

    /// A decoder can start here: the unit begins with a shown key frame and
    /// carries the sequence header in-band.
    #[must_use]
    pub fn is_random_access_point(&self) -> bool {
        self.starts_with_shown_key_frame && self.sequence_headers > 0
    }

    /// Exactly one frame is output, which is what makes a buffer a temporal
    /// unit.
    #[must_use]
    pub fn is_one_temporal_unit(&self) -> bool {
        self.shown_frames == 1
    }
}

/// Formats the OBU structure of a buffer on one line, for dumps:
/// `TD(0) SEQ(11) FRAME[key,shown](48211)`.
#[derive(Debug, Clone, Copy)]
pub struct ObuSummary<'a>(pub &'a [u8]);

impl fmt::Display for ObuSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for obu in ObuReader::new(self.0) {
            if !first {
                f.write_str(" ")?;
            }
            first = false;
            let Ok(obu) = obu else {
                return f.write_str("<malformed>");
            };
            let name = match obu.obu_type {
                ObuType::SequenceHeader => "SEQ",
                ObuType::TemporalDelimiter => "TD",
                ObuType::FrameHeader => "FRAME_HDR",
                ObuType::TileGroup => "TILE_GROUP",
                ObuType::Metadata => "METADATA",
                ObuType::Frame => "FRAME",
                ObuType::RedundantFrameHeader => "REDUNDANT_HDR",
                ObuType::TileList => "TILE_LIST",
                ObuType::Padding => "PADDING",
                ObuType::Reserved(_) => "RESERVED",
            };
            f.write_str(name)?;
            if let Some(start) = obu.frame_header_start() {
                let kind = match start.frame_type {
                    Some(FrameType::Key) => "key",
                    Some(FrameType::Inter) => "inter",
                    Some(FrameType::IntraOnly) => "intra-only",
                    Some(FrameType::Switch) => "switch",
                    None => "show-existing",
                };
                let shown = if start.show_frame { "shown" } else { "hidden" };
                write!(f, "[{kind},{shown}]")?;
            }
            write!(f, "({})", obu.payload.len())?;
            if !obu.has_size_field {
                f.write_str("!nosize")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an OBU with a size field.
    fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![(obu_type << 3) | 0x02];
        let mut size = payload.len();
        loop {
            let byte = u8::try_from(size & 0x7F).expect("masked to 7 bits");
            size >>= 7;
            if size == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
        out.extend_from_slice(payload);
        out
    }

    /// First frame-header byte: show_existing(1) frame_type(2) show_frame(1).
    const KEY_SHOWN: u8 = 0b0001_0000;
    const INTER_SHOWN: u8 = 0b0011_0000;
    const INTER_HIDDEN: u8 = 0b0010_0000;
    const SHOW_EXISTING: u8 = 0b1000_0000;

    #[test]
    fn key_frame_unit_with_in_band_sequence_header() {
        let mut unit = obu(2, &[]);
        unit.extend(obu(1, &[0x00, 0x00, 0x00]));
        unit.extend(obu(6, &[KEY_SHOWN, 1, 2, 3]));
        let info = TemporalUnitInfo::inspect(&unit).expect("well formed");
        assert_eq!(info.obu_count, 3);
        assert_eq!(info.temporal_delimiters, 1);
        assert_eq!(info.sequence_headers, 1);
        assert_eq!(info.shown_frames, 1);
        assert!(info.all_obus_have_size_fields);
        assert!(info.is_random_access_point());
        assert!(info.is_one_temporal_unit());
        assert_eq!(
            ObuSummary(&unit).to_string(),
            "TD(0) SEQ(3) FRAME[key,shown](4)"
        );
    }

    #[test]
    fn inter_frame_is_not_a_random_access_point() {
        let mut unit = obu(2, &[]);
        unit.extend(obu(6, &[INTER_SHOWN, 9]));
        let info = TemporalUnitInfo::inspect(&unit).expect("well formed");
        assert!(!info.is_random_access_point());
        assert!(info.is_one_temporal_unit());
    }

    #[test]
    fn key_frame_without_sequence_header_is_not_a_random_access_point() {
        let unit = obu(6, &[KEY_SHOWN]);
        let info = TemporalUnitInfo::inspect(&unit).expect("well formed");
        assert!(info.starts_with_shown_key_frame);
        assert!(!info.is_random_access_point());
    }

    #[test]
    fn hidden_and_show_existing_frames_are_counted() {
        let mut unit = obu(2, &[]);
        unit.extend(obu(6, &[INTER_HIDDEN, 0]));
        unit.extend(obu(6, &[INTER_SHOWN, 0]));
        let info = TemporalUnitInfo::inspect(&unit).expect("well formed");
        assert_eq!((info.hidden_frames, info.shown_frames), (1, 1));
        assert!(info.is_one_temporal_unit());

        let mut unit = obu(2, &[]);
        unit.extend(obu(3, &[SHOW_EXISTING]));
        let info = TemporalUnitInfo::inspect(&unit).expect("well formed");
        assert_eq!(info.show_existing_frames, 1);
        assert_eq!(info.shown_frames, 1);
        assert!(!info.is_random_access_point());
    }

    #[test]
    fn multi_byte_sizes_and_missing_size_fields() {
        let payload = vec![INTER_SHOWN; 300];
        let unit = obu(6, &payload);
        let parsed: Vec<_> = ObuReader::new(&unit).collect();
        assert_eq!(parsed.len(), 1);
        let first = parsed
            .into_iter()
            .next()
            .expect("one OBU")
            .expect("well formed");
        assert_eq!(first.payload.len(), 300);

        // No size field: the OBU runs to the end of the buffer.
        let raw = [6 << 3, INTER_SHOWN, 7, 7];
        let info = TemporalUnitInfo::inspect(&raw).expect("well formed");
        assert!(!info.all_obus_have_size_fields);
        assert_eq!(info.shown_frames, 1);
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        // Size field larger than the buffer.
        assert!(TemporalUnitInfo::inspect(&[(6 << 3) | 0x02, 10, 0]).is_err());
        // Forbidden bit.
        assert!(TemporalUnitInfo::inspect(&[0x80]).is_err());
        // Unterminated LEB128.
        assert!(TemporalUnitInfo::inspect(&[(6 << 3) | 0x02, 0x80]).is_err());
        // Extension flag with nothing after it.
        assert!(TemporalUnitInfo::inspect(&[(6 << 3) | 0x04]).is_err());
        // An empty buffer has no OBUs and no shown frame.
        let empty = TemporalUnitInfo::inspect(&[]).expect("empty is well formed");
        assert!(!empty.is_one_temporal_unit());
    }

    #[test]
    fn sequence_header_start_is_read() {
        // seq_profile = 0, still_picture = 0, reduced_still_picture_header = 0.
        let header = obu(1, &[0b0000_0000, 0xAA]);
        let start = SequenceHeaderStart::parse(&header).expect("sequence header");
        assert_eq!(start.profile, 0);
        assert!(!start.reduced_still_picture_header);

        let reduced = obu(1, &[0b0001_1000]);
        let start = SequenceHeaderStart::parse(&reduced).expect("sequence header");
        assert!(start.still_picture && start.reduced_still_picture_header);

        assert!(SequenceHeaderStart::parse(&obu(2, &[])).is_err());
    }

    /// The start of a key-frame packet as the RX 9070 XT emits it: temporal
    /// delimiter, then a 24-byte sequence header whose size field is a
    /// two-byte (non-minimal) LEB128.
    #[test]
    fn sequence_header_obu_is_extracted_whole() {
        let sequence_header = [
            0x0A, 0x98, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0xF3, 0x00, 0x00,
            0x0E, 0x5D, 0x4F, 0xFD, 0x9F, 0xE8, 0x01, 0x3E, 0x88, 0x08, 0x08, 0x08, 0x20,
        ];
        let mut unit = vec![0x12, 0x00];
        unit.extend_from_slice(&sequence_header);
        unit.extend(obu(6, &[KEY_SHOWN, 1, 2, 3]));
        assert_eq!(
            sequence_header_obu(&unit).expect("well formed"),
            Some(sequence_header.as_slice())
        );

        let mut inter = obu(2, &[]);
        inter.extend(obu(6, &[INTER_SHOWN]));
        assert_eq!(sequence_header_obu(&inter).expect("well formed"), None);
        assert!(sequence_header_obu(&[0x0A, 0x98]).is_err());
    }
}
