// SPDX-License-Identifier: GPL-3.0-or-later
//! Android sparse images (`simg`, the format `img2simg` writes and
//! fastboot flashes): parse the chunk list, read the expanded image in
//! place ([`SparseReader`], random access), and convert to a raw image.
//!
//! Provenance: written from public descriptions of the format (the
//! "Android sparse image format" write-ups that describe the 28-byte file
//! header with magic 0xED26FF3A, the 12-byte chunk header and the four
//! chunk types raw 0xCAC1, fill 0xCAC2, don't-care 0xCAC3 and CRC32
//! 0xCAC4), confirmed and completed by black-box observation of
//! `img2simg` / `simg2img` (android-sdk-libsparse-utils, Ubuntu 26.04):
//! images made with them from generated data, their headers dumped and
//! their expansion compared byte for byte with ours. No libsparse code was
//! read.
//!
//! Damage: a chunk whose data lies past the end of the file (a truncated
//! download) or in bytes the mapfile marks unrescued is reported, reads as
//! zeros, and its expanded range is listed by [`SparseImage::bad_ranges`].

use std::io::{self, Read, Seek, SeekFrom, Write};

use drivesalvage_discfs::{BadRanges, ByteRange};
use serde::Serialize;

use crate::bytes::{le16, le32};

/// File magic (little-endian u32 at byte 0).
pub const MAGIC: u32 = 0xED26_FF3A;
const RAW: u16 = 0xCAC1;
const FILL: u16 = 0xCAC2;
const DONT_CARE: u16 = 0xCAC3;
const CRC32: u16 = 0xCAC4;
/// Most chunks accepted (a 4 GiB image of 4 KiB blocks alternating
/// raw / don't-care has about 2M).
const MAX_CHUNKS: u32 = 1 << 24;

/// What a chunk expands to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChunkKind {
    /// Data copied from the sparse file at `file_offset`.
    Raw {
        /// Byte offset of the data in the sparse file.
        file_offset: u64,
    },
    /// A 4-byte pattern repeated.
    Fill {
        /// The pattern, as stored.
        pattern: [u8; 4],
    },
    /// Not stored; zeros in the expanded image.
    DontCare,
}

/// One output chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Chunk {
    /// What it holds.
    #[serde(flatten)]
    pub kind: ChunkKind,
    /// First block in the expanded image.
    pub out_block: u64,
    /// Blocks.
    pub blocks: u64,
}

/// A CRC32 chunk: the checksum recorded after `out_block` blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CrcMark {
    /// Blocks of expanded data before it.
    pub out_block: u64,
    /// Recorded CRC32.
    pub crc32: u32,
}

/// A parsed sparse image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SparseImage {
    /// Format version.
    pub major: u16,
    /// Format minor version.
    pub minor: u16,
    /// Block size in bytes.
    pub block_size: u32,
    /// Blocks of the expanded image, as the header records it.
    pub total_blocks: u32,
    /// Chunks, as the header records it.
    pub total_chunks: u32,
    /// CRC32 of the expanded image from the header (0: not recorded).
    pub image_checksum: u32,
    /// Chunks read, in order.
    #[serde(skip)]
    pub chunks: Vec<Chunk>,
    /// CRC32 chunks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub crc_marks: Vec<CrcMark>,
    /// Expanded bytes (`total_blocks * block_size`).
    pub size: u64,
    /// Raw / fill / don't-care chunk counts.
    pub raw_chunks: u64,
    /// Fill chunks.
    pub fill_chunks: u64,
    /// Don't-care chunks.
    pub dont_care_chunks: u64,
    /// Expanded bytes stored as data (raw and fill).
    pub data_bytes: u64,
    /// Expanded byte ranges whose data is missing (truncated file, or not
    /// rescued).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<ByteRange>,
    /// Problems, in file order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

/// Whether `head` (the first bytes of a file) starts a sparse image.
pub fn is_sparse(head: &[u8]) -> bool {
    le32(head, 0) == MAGIC && le16(head, 4) == 1
}

fn read_at<R: Read + Seek>(r: &mut R, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
    r.seek(SeekFrom::Start(pos))?;
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Parse the sparse image in `r` (`file_len` bytes long). `bad` are byte
/// ranges of the sparse file that were not rescued (none: empty).
pub fn parse<R: Read + Seek>(
    r: &mut R,
    file_len: u64,
    bad: &BadRanges,
) -> Result<SparseImage, String> {
    let mut h = [0u8; 28];
    if read_at(r, 0, &mut h).map_err(|e| e.to_string())? < 28 {
        return Err("too short for a sparse image header".into());
    }
    if bad.overlaps(0, 28) {
        return Err("the sparse image header was not rescued".into());
    }
    if le32(&h, 0) != MAGIC {
        return Err("not an Android sparse image (no magic 0xED26FF3A)".into());
    }
    let major = le16(&h, 4);
    let minor = le16(&h, 6);
    let fhdr = le16(&h, 8) as u64;
    let chdr = le16(&h, 10) as u64;
    let block_size = le32(&h, 12);
    let total_blocks = le32(&h, 16);
    let total_chunks = le32(&h, 20);
    let image_checksum = le32(&h, 24);
    if major != 1 {
        return Err(format!(
            "sparse format version {major}.{minor} is not supported (1.x is)"
        ));
    }
    if fhdr < 28 || chdr < 12 || fhdr > 4096 || chdr > 4096 {
        return Err(format!(
            "implausible header sizes: file {fhdr}, chunk {chdr}"
        ));
    }
    if block_size == 0 || !block_size.is_multiple_of(4) || block_size > (1 << 24) {
        return Err(format!("implausible block size {block_size}"));
    }
    if total_chunks > MAX_CHUNKS {
        return Err(format!(
            "{total_chunks} chunks is more than the {MAX_CHUNKS} accepted"
        ));
    }
    let bs = block_size as u64;
    let mut s = SparseImage {
        major,
        minor,
        block_size,
        total_blocks,
        total_chunks,
        image_checksum,
        chunks: Vec::new(),
        crc_marks: Vec::new(),
        size: total_blocks as u64 * bs,
        raw_chunks: 0,
        fill_chunks: 0,
        dont_care_chunks: 0,
        data_bytes: 0,
        missing: Vec::new(),
        issues: Vec::new(),
    };
    let mut pos = fhdr;
    let mut out_block: u64 = 0;
    let mut ch = vec![0u8; chdr as usize];
    for i in 0..total_chunks {
        let got = read_at(r, pos, &mut ch).map_err(|e| e.to_string())?;
        if got < chdr as usize {
            s.issues.push(format!(
                "the file ends at chunk {i} of {total_chunks} (byte {pos}): truncated"
            ));
            break;
        }
        if bad.overlaps(pos, pos + chdr) {
            s.issues.push(format!(
                "chunk {i} header at byte {pos} was not rescued; the rest of the chunk list is lost"
            ));
            break;
        }
        let kind = le16(&ch, 0);
        let blocks = le32(&ch, 4) as u64;
        let total = le32(&ch, 8) as u64;
        let data = total.saturating_sub(chdr);
        let out_end = out_block.saturating_add(blocks);
        if out_end > total_blocks as u64 {
            s.issues.push(format!(
                "chunk {i} ends at block {out_end}, past the {total_blocks} the header records"
            ));
            break;
        }
        match kind {
            RAW => {
                if data != blocks * bs || total < chdr {
                    s.issues.push(format!(
                        "raw chunk {i} records {total} bytes for {blocks} blocks: the chunk list is damaged"
                    ));
                    break;
                }
                let fo = pos + chdr;
                let fend = fo + data;
                if fend > file_len {
                    let have = file_len.saturating_sub(fo);
                    s.missing.push(ByteRange::new(
                        out_block * bs + have.min(data),
                        out_end * bs,
                    ));
                }
                for b in bad.intersect(fo, fend.min(file_len)) {
                    s.missing.push(ByteRange::new(
                        out_block * bs + (b.start - fo),
                        out_block * bs + (b.end - fo),
                    ));
                }
                s.chunks.push(Chunk {
                    kind: ChunkKind::Raw { file_offset: fo },
                    out_block,
                    blocks,
                });
                s.raw_chunks += 1;
                s.data_bytes += data;
            }
            FILL => {
                if data != 4 {
                    s.issues.push(format!(
                        "fill chunk {i} records {total} bytes (expected {}): the chunk list is damaged",
                        chdr + 4
                    ));
                    break;
                }
                let mut p = [0u8; 4];
                let n = read_at(r, pos + chdr, &mut p).map_err(|e| e.to_string())?;
                if n < 4 || bad.overlaps(pos + chdr, pos + chdr + 4) {
                    s.missing.push(ByteRange::new(out_block * bs, out_end * bs));
                }
                s.chunks.push(Chunk {
                    kind: ChunkKind::Fill { pattern: p },
                    out_block,
                    blocks,
                });
                s.fill_chunks += 1;
                s.data_bytes += blocks * bs;
            }
            DONT_CARE => {
                if data != 0 {
                    s.issues.push(format!(
                        "don't-care chunk {i} records {total} bytes: the chunk list is damaged"
                    ));
                    break;
                }
                s.chunks.push(Chunk {
                    kind: ChunkKind::DontCare,
                    out_block,
                    blocks,
                });
                s.dont_care_chunks += 1;
            }
            CRC32 => {
                if data != 4 || blocks != 0 {
                    s.issues.push(format!(
                        "CRC32 chunk {i} records {blocks} blocks and {total} bytes: the chunk list is damaged"
                    ));
                    break;
                }
                let mut p = [0u8; 4];
                if read_at(r, pos + chdr, &mut p).map_err(|e| e.to_string())? == 4 {
                    s.crc_marks.push(CrcMark {
                        out_block,
                        crc32: u32::from_le_bytes(p),
                    });
                }
            }
            t => {
                s.issues.push(format!(
                    "chunk {i} at byte {pos} has unknown type 0x{t:04X}: the chunk list is damaged"
                ));
                break;
            }
        }
        out_block = out_end;
        pos = pos.saturating_add(total.max(chdr));
    }
    if out_block < total_blocks as u64 {
        if s.issues.is_empty() {
            s.issues.push(format!(
                "the chunks cover {out_block} of {total_blocks} blocks"
            ));
        }
        s.missing
            .push(ByteRange::new(out_block * bs, total_blocks as u64 * bs));
    }
    s.missing = BadRanges::from_ranges(s.missing).ranges().to_vec();
    Ok(s)
}

impl SparseImage {
    /// The expanded byte ranges whose data is missing, for a
    /// [`drivesalvage_discfs::DiscImage`] over a [`SparseReader`].
    pub fn bad_ranges(&self) -> BadRanges {
        BadRanges::from_ranges(self.missing.iter().copied())
    }

    /// Index of the chunk holding expanded block `blk`.
    fn chunk_at(&self, blk: u64) -> Option<usize> {
        let i = self
            .chunks
            .partition_point(|c| c.out_block + c.blocks <= blk);
        (i < self.chunks.len() && self.chunks[i].out_block <= blk).then_some(i)
    }
}

/// The expanded image of a sparse file, readable at random.
#[derive(Debug)]
pub struct SparseReader<R> {
    inner: R,
    img: SparseImage,
    pos: u64,
}

impl<R: Read + Seek> SparseReader<R> {
    /// Read `inner` (a sparse file of `file_len` bytes; `bad` its unrescued
    /// ranges) as its expanded image.
    pub fn new(mut inner: R, file_len: u64, bad: &BadRanges) -> Result<Self, String> {
        let img = parse(&mut inner, file_len, bad)?;
        Ok(SparseReader { inner, img, pos: 0 })
    }

    /// The parsed header and chunk list.
    pub fn image(&self) -> &SparseImage {
        &self.img
    }

    /// The wrapped reader.
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read + Seek> Read for SparseReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.img.size {
            return Ok(0);
        }
        let bs = self.img.block_size as u64;
        let want = (buf.len() as u64).min(self.img.size - self.pos) as usize;
        let blk = self.pos / bs;
        let Some(ci) = self.img.chunk_at(blk) else {
            // Not covered by any chunk (truncated list): zeros up to the next chunk.
            let next = self
                .img
                .chunks
                .iter()
                .map(|c| c.out_block * bs)
                .find(|&s| s > self.pos)
                .unwrap_or(self.img.size);
            let n = want.min((next - self.pos) as usize);
            buf[..n].fill(0);
            self.pos += n as u64;
            return Ok(n);
        };
        let c = self.img.chunks[ci];
        let cstart = c.out_block * bs;
        let cend = (c.out_block + c.blocks) * bs;
        let n = want.min((cend - self.pos) as usize);
        let off = self.pos - cstart;
        match c.kind {
            ChunkKind::DontCare => buf[..n].fill(0),
            ChunkKind::Fill { pattern } => {
                for (i, b) in buf[..n].iter_mut().enumerate() {
                    *b = pattern[((off + i as u64) % 4) as usize];
                }
            }
            ChunkKind::Raw { file_offset } => {
                let got = read_at(&mut self.inner, file_offset + off, &mut buf[..n])?;
                buf[got..n].fill(0);
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for SparseReader<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.img.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        let p =
            p.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        self.pos = p;
        Ok(p)
    }
}

/// The outcome of [`unsparse`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UnsparseReport {
    /// Bytes of the raw image.
    pub bytes: u64,
    /// Bytes written as data (the rest are holes in the output file).
    pub data_bytes: u64,
    /// CRC32 chunks checked / matching.
    pub crc_checked: u64,
    /// CRC32 chunks that matched.
    pub crc_ok: u64,
    /// Whole-image CRC32 from the header: `Some(true)` matched,
    /// `Some(false)` did not, `None` not recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_crc_ok: Option<bool>,
    /// CRC32 of the expanded image.
    pub crc32: String,
    /// Expanded ranges written as zeros because their data is missing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<ByteRange>,
    /// Stopped before the end.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

/// Expand a sparse image into `out` (positioned at 0, empty). Don't-care
/// chunks become holes (seek); the file is sized at the end.
/// `progress(done, total)` returning false stops.
pub fn unsparse<R: Read + Seek, W: Write + Seek>(
    sr: &mut SparseReader<R>,
    out: &mut W,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> io::Result<UnsparseReport> {
    let img = sr.img.clone();
    let bs = img.block_size as u64;
    let mut rep = UnsparseReport {
        bytes: img.size,
        missing: img.missing.clone(),
        ..Default::default()
    };
    let mut crc = crc32fast::Hasher::new();
    let mut marks = img.crc_marks.iter().peekable();
    let mut buf = vec![0u8; 1 << 20];
    let zero = vec![0u8; 1 << 20];
    let mut done_blocks = 0u64;
    let check = |crc: &crc32fast::Hasher,
                 at: u64,
                 rep: &mut UnsparseReport,
                 marks: &mut std::iter::Peekable<std::slice::Iter<'_, CrcMark>>| {
        while let Some(m) = marks.peek() {
            if m.out_block > at {
                break;
            }
            if m.out_block == at {
                rep.crc_checked += 1;
                if crc.clone().finalize() == m.crc32 {
                    rep.crc_ok += 1;
                }
            }
            marks.next();
        }
    };
    check(&crc, 0, &mut rep, &mut marks);
    for c in &img.chunks {
        if c.out_block > done_blocks {
            // A gap (damaged list): zeros.
            let gap = (c.out_block - done_blocks) * bs;
            let mut left = gap;
            while left > 0 {
                let n = left.min(zero.len() as u64) as usize;
                crc.update(&zero[..n]);
                left -= n as u64;
            }
            out.seek(SeekFrom::Current(gap as i64))?;
        }
        let len = c.blocks * bs;
        if c.kind == ChunkKind::DontCare {
            let mut left = len;
            while left > 0 {
                let n = left.min(zero.len() as u64) as usize;
                crc.update(&zero[..n]);
                left -= n as u64;
            }
            out.seek(SeekFrom::Current(len as i64))?;
        } else {
            sr.seek(SeekFrom::Start(c.out_block * bs))?;
            let mut left = len;
            while left > 0 {
                let n = left.min(buf.len() as u64) as usize;
                sr.read_exact(&mut buf[..n])?;
                crc.update(&buf[..n]);
                out.write_all(&buf[..n])?;
                rep.data_bytes += n as u64;
                left -= n as u64;
                if !progress(c.out_block * bs + (len - left), img.size) {
                    rep.cancelled = true;
                    return Ok(rep);
                }
            }
        }
        done_blocks = c.out_block + c.blocks;
        check(&crc, done_blocks, &mut rep, &mut marks);
    }
    let fin = crc.finalize();
    rep.crc32 = format!("{fin:08x}");
    if img.image_checksum != 0 && done_blocks == img.total_blocks as u64 {
        rep.image_crc_ok = Some(fin == img.image_checksum);
    }
    progress(img.size, img.size);
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A sparse image of `blocks` described by (type, blocks, payload).
    pub(crate) fn build(bs: u32, chunks: &[(u16, u32, Vec<u8>)]) -> Vec<u8> {
        let total: u32 = chunks.iter().map(|c| c.1).sum();
        let mut v = Vec::new();
        v.extend_from_slice(&MAGIC.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&28u16.to_le_bytes());
        v.extend_from_slice(&12u16.to_le_bytes());
        v.extend_from_slice(&bs.to_le_bytes());
        v.extend_from_slice(&total.to_le_bytes());
        v.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        for (t, n, p) in chunks {
            v.extend_from_slice(&t.to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend_from_slice(&n.to_le_bytes());
            v.extend_from_slice(&(12 + p.len() as u32).to_le_bytes());
            v.extend_from_slice(p);
        }
        v
    }

    fn sample() -> (Vec<u8>, Vec<u8>) {
        let raw: Vec<u8> = (0..8192u32).map(|i| (i * 7 % 251) as u8).collect();
        let s = build(
            4096,
            &[
                (RAW, 2, raw.clone()),
                (DONT_CARE, 3, vec![]),
                (FILL, 1, vec![1, 2, 3, 4]),
                (CRC32, 0, vec![0, 0, 0, 0]),
            ],
        );
        let mut exp = raw;
        exp.extend(vec![0u8; 3 * 4096]);
        exp.extend([1u8, 2, 3, 4].repeat(1024));
        (s, exp)
    }

    #[test]
    fn expands_all_chunk_types() {
        let (s, exp) = sample();
        let len = s.len() as u64;
        let mut r = SparseReader::new(Cursor::new(s), len, &BadRanges::new()).unwrap();
        assert_eq!(r.image().size, exp.len() as u64);
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, exp);
        // Random access across a chunk boundary.
        r.seek(SeekFrom::Start(8190)).unwrap();
        let mut b = [9u8; 4];
        r.read_exact(&mut b).unwrap();
        assert_eq!(b, [exp[8190], exp[8191], 0, 0]);
        let mut out = Cursor::new(Vec::new());
        let rep = unsparse(&mut r, &mut out, &mut |_, _| true).unwrap();
        let mut o = out.into_inner();
        o.resize(rep.bytes as usize, 0);
        assert_eq!(o, exp);
        assert_eq!(rep.crc_checked, 1);
        assert_eq!(rep.crc_ok, 0, "the test CRC is zero, the data's is not");
    }

    #[test]
    fn truncated_file_marks_missing() {
        let (s, exp) = sample();
        let cut = &s[..28 + 12 + 5000];
        let mut r = SparseReader::new(
            Cursor::new(cut.to_vec()),
            cut.len() as u64,
            &BadRanges::new(),
        )
        .unwrap();
        let bad = r.image().bad_ranges();
        assert!(bad.overlaps(5000, 5001));
        assert!(!bad.overlaps(0, 5000));
        assert!(bad.overlaps(exp.len() as u64 - 1, exp.len() as u64));
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got.len(), exp.len());
        assert_eq!(&got[..5000], &exp[..5000]);
    }

    #[test]
    fn fuzz_never_panics() {
        let (s, _) = sample();
        let mut seed = 0x1234_5678u32;
        for i in 0u32..3000 {
            let mut v = s.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let cut = (seed as usize) % (v.len() + 1);
            if i.is_multiple_of(2) {
                v.truncate(cut.max(1));
            } else {
                let p = cut % v.len();
                v[p] ^= 1 << (seed % 8);
            }
            let len = v.len() as u64;
            if let Ok(mut r) = SparseReader::new(Cursor::new(v), len, &BadRanges::new()) {
                let mut sink = Vec::new();
                let _ = r.by_ref().take(1 << 22).read_to_end(&mut sink);
            }
        }
    }
}
