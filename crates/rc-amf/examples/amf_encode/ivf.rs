//! IVF container writer: a 32-byte file header, then per frame a 12-byte
//! header (size, timestamp) and the temporal unit. `ffmpeg`, `ffprobe`,
//! `dav1d` and `aomdec` all read it.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

pub struct IvfWriter {
    file: BufWriter<File>,
    frames: u32,
}

impl IvfWriter {
    /// Creates the file. One timestamp unit is `rate_den / rate_num`
    /// seconds, so with the frame rate as the time base a frame index is
    /// its own timestamp.
    pub fn create(
        path: &Path,
        width: u32,
        height: u32,
        rate_num: u32,
        rate_den: u32,
    ) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = BufWriter::with_capacity(4 << 20, File::create(path)?);
        let dimension = |value: u32| u16::try_from(value).map_err(io::Error::other);
        file.write_all(b"DKIF")?;
        file.write_all(&0u16.to_le_bytes())?; // version
        file.write_all(&32u16.to_le_bytes())?; // header length
        file.write_all(b"AV01")?;
        file.write_all(&dimension(width)?.to_le_bytes())?;
        file.write_all(&dimension(height)?.to_le_bytes())?;
        file.write_all(&rate_num.to_le_bytes())?;
        file.write_all(&rate_den.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?; // frame count, patched in finish
        file.write_all(&0u32.to_le_bytes())?; // unused
        Ok(Self { file, frames: 0 })
    }

    pub fn write_frame(&mut self, timestamp: u64, data: &[u8]) -> io::Result<()> {
        let size = u32::try_from(data.len()).map_err(io::Error::other)?;
        self.file.write_all(&size.to_le_bytes())?;
        self.file.write_all(&timestamp.to_le_bytes())?;
        self.file.write_all(data)?;
        self.frames += 1;
        Ok(())
    }

    /// Patches the frame count into the header and flushes.
    pub fn finish(mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(24))?;
        self.file.write_all(&self.frames.to_le_bytes())?;
        self.file.flush()
    }
}
