//! A small, independent MP4 reader used to check the writers' structure.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct TopBox {
    pub kind: String,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Default, Clone)]
pub struct Trak {
    pub track_id: u32,
    pub handler: String,
    pub tkhd_duration: u64,
    pub width: u32,
    pub height: u32,
    pub timescale: u32,
    pub media_duration: u64,
    pub edits: Vec<(u64, i64)>,
    pub entry: String,
    pub av1c: Vec<u8>,
    pub colr: Vec<u8>,
    pub esds: Vec<u8>,
    pub stts: Vec<(u32, u32)>,
    pub has_ctts: bool,
    pub sync: Option<Vec<u32>>,
    pub stsc: Vec<(u32, u32, u32)>,
    pub sizes: Vec<u32>,
    pub chunk_offsets: Vec<u64>,
    pub co64: bool,
}

impl Trak {
    /// `(file offset, size)` of every sample.
    pub fn samples(&self) -> Vec<(u64, u32)> {
        let mut out = Vec::new();
        let mut sample = 0usize;
        for (ci, offset) in self.chunk_offsets.iter().enumerate() {
            let chunk_no = u32::try_from(ci + 1).unwrap();
            let per_chunk = self.stsc.iter().rev().find(|e| e.0 <= chunk_no).unwrap().1;
            let mut pos = *offset;
            for _ in 0..per_chunk {
                let size = self.sizes[sample];
                out.push((pos, size));
                pos += u64::from(size);
                sample += 1;
            }
        }
        assert_eq!(
            sample,
            self.sizes.len(),
            "stsc/stco do not cover all samples"
        );
        out
    }

    pub fn sample_count(&self) -> usize {
        self.sizes.len()
    }
}

#[derive(Debug, Default, Clone)]
pub struct Moov {
    pub timescale: u32,
    pub duration: u64,
    pub has_mvex: bool,
    pub tracks: Vec<Trak>,
}

impl Moov {
    pub fn track(&self, handler: &str) -> Option<&Trak> {
        self.tracks.iter().find(|t| t.handler == handler)
    }
}

#[derive(Debug, Clone)]
pub struct Mp4 {
    pub top: Vec<TopBox>,
    pub moov: Option<Moov>,
    pub file_size: u64,
}

impl Mp4 {
    pub fn top_kinds(&self) -> Vec<&str> {
        self.top.iter().map(|b| b.kind.as_str()).collect()
    }
}

pub fn read(path: &Path) -> Mp4 {
    let mut f = File::open(path).unwrap();
    let file_size = f.metadata().unwrap().len();
    let mut top = Vec::new();
    let mut moov = None;
    let mut pos = 0u64;
    while pos + 8 <= file_size {
        f.seek(SeekFrom::Start(pos)).unwrap();
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).unwrap();
        let mut size = u64::from(u32::from_be_bytes(h[..4].try_into().unwrap()));
        let kind = String::from_utf8_lossy(&h[4..8]).into_owned();
        let mut header = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16]).unwrap();
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            header = 16;
        } else if size == 0 {
            size = file_size - pos;
        }
        assert!(size >= header, "box {kind} at {pos} has size {size}");
        if kind == "moov" && moov.is_none() && pos + size <= file_size {
            let mut body = vec![0u8; usize::try_from(size - header).unwrap()];
            f.read_exact(&mut body).unwrap();
            moov = Some(parse_moov(&body));
        }
        top.push(TopBox {
            kind,
            offset: pos,
            size,
        });
        pos += size;
    }
    Mp4 {
        top,
        moov,
        file_size,
    }
}

/// Reads `len` bytes at `offset`.
pub fn read_at(path: &Path, offset: u64, len: u32) -> Vec<u8> {
    let mut f = File::open(path).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    let mut buf = vec![0u8; usize::try_from(len).unwrap()];
    f.read_exact(&mut buf).unwrap();
    buf
}

/// Child boxes of a container body: `(type, body)`.
pub fn children(mut data: &[u8]) -> Vec<(String, &[u8])> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let size = usize::try_from(u32::from_be_bytes(data[..4].try_into().unwrap())).unwrap();
        let kind = String::from_utf8_lossy(&data[4..8]).into_owned();
        assert!(
            size >= 8 && size <= data.len(),
            "bad box {kind} size {size}"
        );
        out.push((kind, &data[8..size]));
        data = &data[size..];
    }
    assert!(data.is_empty(), "trailing bytes in container");
    out
}

fn child<'a>(data: &'a [u8], kind: &str) -> Option<&'a [u8]> {
    children(data)
        .into_iter()
        .find(|(k, _)| k == kind)
        .map(|(_, b)| b)
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

fn parse_moov(body: &[u8]) -> Moov {
    let mut moov = Moov::default();
    for (kind, b) in children(body) {
        match kind.as_str() {
            "mvhd" => {
                if b[0] == 1 {
                    moov.timescale = be32(b, 20);
                    moov.duration = be64(b, 24);
                } else {
                    moov.timescale = be32(b, 12);
                    moov.duration = u64::from(be32(b, 16));
                }
            }
            "trak" => moov.tracks.push(parse_trak(b)),
            "mvex" => moov.has_mvex = true,
            _ => {}
        }
    }
    moov
}

fn parse_trak(body: &[u8]) -> Trak {
    let mut t = Trak::default();
    let tkhd = child(body, "tkhd").unwrap();
    if tkhd[0] == 1 {
        t.track_id = be32(tkhd, 20);
        t.tkhd_duration = be64(tkhd, 28);
    } else {
        t.track_id = be32(tkhd, 12);
        t.tkhd_duration = u64::from(be32(tkhd, 20));
    }
    t.width = be32(tkhd, tkhd.len() - 8) >> 16;
    t.height = be32(tkhd, tkhd.len() - 4) >> 16;
    if let Some(edts) = child(body, "edts") {
        let elst = child(edts, "elst").unwrap();
        let count = usize::try_from(be32(elst, 4)).unwrap();
        for i in 0..count {
            if elst[0] == 1 {
                let at = 8 + i * 20;
                t.edits.push((
                    be64(elst, at),
                    i64::from_be_bytes(elst[at + 8..at + 16].try_into().unwrap()),
                ));
            } else {
                let at = 8 + i * 12;
                t.edits.push((
                    u64::from(be32(elst, at)),
                    i64::from(i32::from_be_bytes(elst[at + 4..at + 8].try_into().unwrap())),
                ));
            }
        }
    }
    let mdia = child(body, "mdia").unwrap();
    let mdhd = child(mdia, "mdhd").unwrap();
    if mdhd[0] == 1 {
        t.timescale = be32(mdhd, 20);
        t.media_duration = be64(mdhd, 24);
    } else {
        t.timescale = be32(mdhd, 12);
        t.media_duration = u64::from(be32(mdhd, 16));
    }
    let hdlr = child(mdia, "hdlr").unwrap();
    t.handler = String::from_utf8_lossy(&hdlr[8..12]).into_owned();
    let stbl = child(child(mdia, "minf").unwrap(), "stbl").unwrap();
    for (kind, b) in children(stbl) {
        match kind.as_str() {
            "stsd" => {
                let entries = children(&b[8..]);
                assert_eq!(entries.len(), 1);
                let (entry, eb) = &entries[0];
                t.entry.clone_from(entry);
                let skip = if entry == "av01" { 78 } else { 28 };
                for (k, cb) in children(&eb[skip..]) {
                    match k.as_str() {
                        "av1C" => t.av1c = cb.to_vec(),
                        "colr" => t.colr = cb.to_vec(),
                        "esds" => t.esds = cb.to_vec(),
                        _ => {}
                    }
                }
            }
            "stts" => {
                for i in 0..usize::try_from(be32(b, 4)).unwrap() {
                    t.stts.push((be32(b, 8 + i * 8), be32(b, 12 + i * 8)));
                }
            }
            "ctts" => t.has_ctts = true,
            "stss" => {
                let n = usize::try_from(be32(b, 4)).unwrap();
                t.sync = Some((0..n).map(|i| be32(b, 8 + i * 4)).collect());
            }
            "stsc" => {
                for i in 0..usize::try_from(be32(b, 4)).unwrap() {
                    let at = 8 + i * 12;
                    t.stsc.push((be32(b, at), be32(b, at + 4), be32(b, at + 8)));
                }
            }
            "stsz" => {
                assert_eq!(be32(b, 4), 0, "fixed sample size not expected");
                let n = usize::try_from(be32(b, 8)).unwrap();
                t.sizes = (0..n).map(|i| be32(b, 12 + i * 4)).collect();
            }
            "stco" => {
                let n = usize::try_from(be32(b, 4)).unwrap();
                t.chunk_offsets = (0..n).map(|i| u64::from(be32(b, 8 + i * 4))).collect();
            }
            "co64" => {
                t.co64 = true;
                let n = usize::try_from(be32(b, 4)).unwrap();
                t.chunk_offsets = (0..n).map(|i| be64(b, 8 + i * 8)).collect();
            }
            _ => {}
        }
    }
    t
}
