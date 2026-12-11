//! A growable byte buffer for writing ISOBMFF boxes with patched sizes.

use crate::Error;

#[derive(Debug, Default)]
pub(crate) struct BoxBuf {
    buf: Vec<u8>,
    open: Vec<usize>,
}

impl BoxBuf {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&mut self) {
        self.buf.clear();
        self.open.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Opens a box; its size is filled in by [`Self::end`].
    pub(crate) fn begin(&mut self, fourcc: &[u8; 4]) {
        self.open.push(self.buf.len());
        self.u32(0);
        self.bytes(fourcc);
    }

    /// Opens a full box (box with version and flags).
    pub(crate) fn begin_full(&mut self, fourcc: &[u8; 4], version: u8, flags: u32) {
        self.begin(fourcc);
        self.u32((u32::from(version) << 24) | (flags & 0x00FF_FFFF));
    }

    /// Closes the innermost open box and writes its size.
    pub(crate) fn end(&mut self) -> Result<(), Error> {
        let start = self
            .open
            .pop()
            .ok_or(Error::Internal("box end without begin"))?;
        let size =
            u32::try_from(self.buf.len() - start).map_err(|_| Error::Overflow("box size"))?;
        self.patch_u32(start, size)
    }

    pub(crate) fn patch_u32(&mut self, at: usize, value: u32) -> Result<(), Error> {
        let slot = self
            .buf
            .get_mut(at..at + 4)
            .ok_or(Error::Internal("patch outside buffer"))?;
        slot.copy_from_slice(&value.to_be_bytes());
        Ok(())
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub(crate) fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
    pub(crate) fn zeros(&mut self, n: usize) {
        self.buf.resize(self.buf.len() + n, 0);
    }

    /// Appends an `mdat` header for `payload` bytes (64-bit when the box
    /// would not fit 32 bits) and returns the header length.
    pub(crate) fn mdat_header(&mut self, payload: u64) -> u64 {
        match u32::try_from(payload + 8) {
            Ok(size) => {
                self.u32(size);
                self.bytes(b"mdat");
                8
            }
            Err(_) => {
                self.u32(1);
                self.bytes(b"mdat");
                self.u64(payload + 16);
                16
            }
        }
    }
}

/// Converts a length to `u64` (lossless on every supported target).
pub(crate) fn len64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// Converts a length or count to a `u32` box field.
pub(crate) fn u32_field(value: usize, what: &'static str) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| Error::Overflow(what))
}
