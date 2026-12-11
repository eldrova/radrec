//! Minimal 16-bit PCM WAV reading and writing, for diagnostics tools.

use std::io::{self, Read, Seek, SeekFrom, Write};

/// Writes a 16-bit PCM WAV, patching the sizes on [`WavWriter::finish`].
#[derive(Debug)]
pub struct WavWriter<W: Write + Seek> {
    inner: W,
    data_bytes: u64,
}

impl<W: Write + Seek> WavWriter<W> {
    pub fn new(mut inner: W, sample_rate: u32, channels: u16) -> io::Result<Self> {
        let block = channels * 2;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&channels.to_le_bytes());
        h.extend_from_slice(&sample_rate.to_le_bytes());
        h.extend_from_slice(&(sample_rate * u32::from(block)).to_le_bytes());
        h.extend_from_slice(&block.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&0u32.to_le_bytes());
        inner.write_all(&h)?;
        Ok(Self {
            inner,
            data_bytes: 0,
        })
    }

    pub fn write_samples(&mut self, samples: &[i16]) -> io::Result<()> {
        let mut buf = [0u8; 4096];
        for chunk in samples.chunks(buf.len() / 2) {
            let n = chunk.len() * 2;
            for (d, s) in buf.as_chunks_mut::<2>().0.iter_mut().zip(chunk) {
                *d = s.to_le_bytes();
            }
            self.inner.write_all(buf.get(..n).unwrap_or(&[]))?;
            self.data_bytes += u64::try_from(n).unwrap_or(0);
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        let data = u32::try_from(self.data_bytes).unwrap_or(u32::MAX);
        self.inner.seek(SeekFrom::Start(4))?;
        self.inner
            .write_all(&data.saturating_add(36).to_le_bytes())?;
        self.inner.seek(SeekFrom::Start(40))?;
        self.inner.write_all(&data.to_le_bytes())?;
        self.inner.seek(SeekFrom::End(0))?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

/// A decoded 16-bit PCM WAV.
#[derive(Debug, Clone)]
pub struct Wav {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved samples.
    pub samples: Vec<i16>,
}

/// Reads a 16-bit PCM WAV (as written by [`WavWriter`] or ffmpeg).
pub fn read_wav(mut r: impl Read) -> io::Result<Wav> {
    let mut bytes = Vec::new();
    r.read_to_end(&mut bytes)?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "not a 16-bit PCM WAV");
    if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err(bad());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u32, u16)> = None;
    while let Some(head) = bytes.get(pos..pos + 8) {
        let id = head.get(0..4).ok_or_else(bad)?;
        let size = u32::from_le_bytes(
            head.get(4..8)
                .ok_or_else(bad)?
                .try_into()
                .map_err(|_| bad())?,
        );
        let size = usize::try_from(size).map_err(|_| bad())?;
        let body_start = pos + 8;
        let body = bytes
            .get(body_start..(body_start + size).min(bytes.len()))
            .ok_or_else(bad)?;
        if id == b"fmt " {
            let get16 = |o: usize| -> io::Result<u16> {
                Ok(u16::from_le_bytes(
                    body.get(o..o + 2)
                        .ok_or_else(bad)?
                        .try_into()
                        .map_err(|_| bad())?,
                ))
            };
            let tag = get16(0)?;
            let channels = get16(2)?;
            let rate = u32::from_le_bytes(
                body.get(4..8)
                    .ok_or_else(bad)?
                    .try_into()
                    .map_err(|_| bad())?,
            );
            let bits = get16(14)?;
            if (tag != 1 && tag != 0xFFFE) || bits != 16 {
                return Err(bad());
            }
            fmt = Some((rate, channels));
        } else if id == b"data" {
            let (sample_rate, channels) = fmt.ok_or_else(bad)?;
            let samples = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .collect();
            return Ok(Wav {
                sample_rate,
                channels,
                samples,
            });
        }
        pos = body_start + size + (size & 1);
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn round_trip() {
        let mut w = WavWriter::new(Cursor::new(Vec::new()), 48_000, 2).unwrap();
        w.write_samples(&[1, -2, 3, -4]).unwrap();
        let bytes = w.finish().unwrap().into_inner();
        assert_eq!(bytes.len(), 44 + 8);
        let wav = read_wav(Cursor::new(bytes)).unwrap();
        assert_eq!(wav.sample_rate, 48_000);
        assert_eq!(wav.channels, 2);
        assert_eq!(wav.samples, vec![1, -2, 3, -4]);
    }
}
