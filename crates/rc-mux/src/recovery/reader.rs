//! Reading the file: handles, boxes, the header and the first `moov`.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::boxes::len64;
use crate::recording::SLOT_LEN;
use crate::{Error, mp4};

/// Opens for reading and writing; nothing else may write meanwhile, and a
/// recording that is still being written cannot be opened at all.
pub(super) fn open_exclusive(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

/// Reads into `buf` from `pos`; returns how much was there (less than the
/// buffer only at the end of the file).
pub(crate) fn read_at(file: &mut File, pos: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    file.seek(SeekFrom::Start(pos))?;
    let mut filled = 0usize;
    while let Some(rest) = buf.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        match file.read(rest) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

pub(super) fn be16(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}

pub(crate) fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

pub(crate) fn be64(data: &[u8], at: usize) -> Option<u64> {
    let bytes = data.get(at..at.checked_add(8)?)?;
    Some(u64::from_be_bytes(bytes.try_into().ok()?))
}

pub(crate) fn fourcc(data: &[u8], at: usize) -> Option<[u8; 4]> {
    data.get(at..at.checked_add(4)?)?.try_into().ok()
}

pub(crate) fn usize_of(v: u64) -> Option<usize> {
    usize::try_from(v).ok()
}

/// A box header read from the file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BoxHeader {
    pub(crate) kind: [u8; 4],
    /// Size of the whole box.
    pub(crate) size: u64,
    /// Length of the header: 8, or 16 with a 64-bit size.
    pub(crate) header: u64,
}

/// The header of the box at `pos`, or `None` if there is no whole, sane
/// header there (end of file, zeros, a size smaller than the header).
pub(crate) fn box_header_at(
    file: &mut File,
    pos: u64,
    len: u64,
) -> std::io::Result<Option<BoxHeader>> {
    if pos >= len {
        return Ok(None);
    }
    let mut raw = [0u8; 16];
    let got = read_at(file, pos, &mut raw)?;
    let raw = raw.get(..got).unwrap_or(&[]);
    let (Some(size), Some(kind)) = (be32(raw, 0), fourcc(raw, 4)) else {
        return Ok(None);
    };
    let (size, header) = if size == 1 {
        match be64(raw, 8) {
            Some(large) => (large, 16),
            None => return Ok(None),
        }
    } else {
        (u64::from(size), 8)
    };
    if size < header {
        return Ok(None);
    }
    Ok(Some(BoxHeader { kind, size, header }))
}

/// The boxes directly inside `data` as `(type, body)`. Stops at the first
/// box that does not fit.
pub(crate) fn boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let size = usize_of(u64::from(be32(data, pos)?))?;
        let kind = fourcc(data, pos + 4)?;
        if size < 8 {
            return None;
        }
        let body = data.get(pos + 8..pos.checked_add(size)?)?;
        pos += size;
        Some((kind, body))
    })
}

pub(crate) fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(k, _)| k == kind).map(|(_, body)| body)
}

// ---------------------------------------------------------------------------
// The file header
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Header {
    Finished,
    Unfinished { slot_pos: u64 },
    Foreign(&'static str),
}

pub(crate) fn read_header(file: &mut File, len: u64) -> Result<Header, Error> {
    let ftyp = mp4::ftyp_bytes(&mp4::RECORDING_BRANDS)?;
    let mut head = vec![0u8; ftyp.len() + SLOT_LEN];
    let got = read_at(file, 0, &mut head)?;
    if got < head.len() {
        return Ok(Header::Foreign("shorter than a recording's header"));
    }
    if head.get(..ftyp.len()) != Some(&ftyp[..]) {
        return Ok(Header::Foreign("the file type box is not a recording's"));
    }
    let slot = head.get(ftyp.len()..).unwrap_or(&[]);
    let slot_pos = len64(ftyp.len());
    let (Some(size), Some(kind), Some(large)) = (be32(slot, 0), fourcc(slot, 4), be64(slot, 8))
    else {
        return Ok(Header::Foreign("shorter than a recording's header"));
    };
    // The switch writes all 16 bytes at once, but a torn write that mixes
    // the two forms is still unmistakably ours and is treated as unfinished.
    if !(matches!(size, 1 | 16) && (&kind == b"free" || &kind == b"mdat")) {
        return Ok(Header::Foreign("no placeholder after the file type box"));
    }
    if size == 1
        && &kind == b"mdat"
        && let Some(moov_pos) = slot_pos.checked_add(large)
        && let Some(moov) = box_header_at(file, moov_pos, len)?
        && &moov.kind == b"moov"
        && moov_pos.checked_add(moov.size) == Some(len)
    {
        return Ok(Header::Finished);
    }
    Ok(Header::Unfinished { slot_pos })
}

/// The largest `moov` or `moof` this reads into memory. A fragment's `moof`
/// is a few kilobytes; one this large is not ours.
pub(super) const MAX_HEADER_BOX: u64 = 64 << 20;

/// The `moov` written with the first fragment (its body), or `None` if the
/// file ends before it is complete.
pub(super) fn read_init_moov(
    file: &mut File,
    pos: u64,
    len: u64,
) -> Result<Option<Vec<u8>>, Error> {
    let Some(header) = box_header_at(file, pos, len)? else {
        // Nothing after the header, or zeros: the recording never got as far
        // as its first fragment.
        let mut probe = [0u8; 8];
        let got = read_at(file, pos, &mut probe)?;
        let zeros = probe.iter().take(got).all(|b| *b == 0);
        return if zeros {
            Ok(None)
        } else {
            Err(Error::NotARecording(
                "no track description after the header",
            ))
        };
    };
    if &header.kind != b"moov" {
        return Err(Error::NotARecording(
            "no track description after the header",
        ));
    }
    if header.header != 8 || header.size > MAX_HEADER_BOX {
        return Err(Error::NotARecording("track description of impossible size"));
    }
    if pos + header.size > len {
        return Ok(None);
    }
    let size = usize_of(header.size).ok_or(Error::Overflow("box size"))?;
    let mut moov = vec![0u8; size];
    if read_at(file, pos, &mut moov)? < size {
        return Ok(None);
    }
    Ok(Some(moov))
}
