// SPDX-License-Identifier: GPL-3.0-or-later
//! Chunk checksums: CRC-32 (ISO-HDLC) of every `chunk_size` bytes of a file.
//!
//! Observation logs only grow, so their checksums are extended: the full chunks
//! already summed are kept and only the last partial chunk and the new bytes are
//! read.
//!
//! Provenance: original code; the CRC is `drivesalvage-merge`'s CRC-32/ISO-HDLC
//! (the catalogue parameters are cited there).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use drivesalvage_merge::crc32::Crc32;
use serde_json::Map;

use crate::manifest::{Chunks, CHECKSUM_ALGORITHM};

fn hex(c: u32) -> String {
    format!("{c:08x}")
}

/// Checksums of the empty prefix.
pub fn empty(chunk_size: u64) -> Chunks {
    Chunks {
        algorithm: CHECKSUM_ALGORITHM.into(),
        chunk_size,
        sums: Vec::new(),
        extra: Map::new(),
    }
}

/// Sums of `[from, to)` of `f` in chunks, `from` a multiple of `chunk_size`.
fn sum_range(f: &mut File, from: u64, to: u64, chunk_size: u64) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    f.seek(SeekFrom::Start(from))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = from;
    while pos < to {
        let chunk_end = (pos + chunk_size).min(to);
        let mut c = Crc32::new();
        while pos < chunk_end {
            let n = (chunk_end - pos).min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n])?;
            c.update(&buf[..n]);
            pos += n as u64;
        }
        out.push(hex(c.finish()));
    }
    Ok(out)
}

/// Checksums of the first `len` bytes of `path`.
pub fn of_file(path: &Path, len: u64, chunk_size: u64) -> io::Result<Chunks> {
    let mut f = File::open(path)?;
    let mut c = empty(chunk_size);
    c.sums = sum_range(&mut f, 0, len, chunk_size)?;
    Ok(c)
}

/// Checksums of the first `new_len` bytes of `path`, reusing the full chunks of
/// `old` (which covered the first `old_len` bytes).
pub fn extend(path: &Path, old: &Chunks, old_len: u64, new_len: u64) -> io::Result<Chunks> {
    let cs = old.chunk_size.max(1);
    if old.algorithm != CHECKSUM_ALGORITHM || new_len < old_len {
        return of_file(path, new_len, cs);
    }
    let full = (old_len / cs) as usize;
    let keep = full.min(old.sums.len());
    let mut f = File::open(path)?;
    let mut c = old.clone();
    c.sums.truncate(keep);
    c.sums
        .extend(sum_range(&mut f, keep as u64 * cs, new_len, cs)?);
    Ok(c)
}

/// Checksums of bytes in memory.
pub fn of_bytes(bytes: &[u8], chunk_size: u64) -> Chunks {
    let mut c = empty(chunk_size);
    c.sums = bytes
        .chunks(chunk_size.max(1) as usize)
        .map(|b| {
            let mut s = Crc32::new();
            s.update(b);
            hex(s.finish())
        })
        .collect();
    c
}

/// Incremental checksums of a stream being written or copied.
#[derive(Debug)]
pub struct Summer {
    chunks: Chunks,
    cur: Crc32,
    in_chunk: u64,
    total: u64,
}

impl Summer {
    /// A fresh summer.
    pub fn new(chunk_size: u64) -> Self {
        Summer {
            chunks: empty(chunk_size.max(1)),
            cur: Crc32::new(),
            in_chunk: 0,
            total: 0,
        }
    }

    /// Feeds bytes.
    pub fn update(&mut self, mut b: &[u8]) {
        let cs = self.chunks.chunk_size;
        while !b.is_empty() {
            let n = ((cs - self.in_chunk) as usize).min(b.len());
            self.cur.update(&b[..n]);
            self.in_chunk += n as u64;
            self.total += n as u64;
            b = &b[n..];
            if self.in_chunk == cs {
                self.chunks.sums.push(hex(self.cur.finish()));
                self.cur = Crc32::new();
                self.in_chunk = 0;
            }
        }
    }

    /// Bytes fed.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// The checksums of everything fed.
    pub fn finish(mut self) -> Chunks {
        if self.in_chunk > 0 {
            self.chunks.sums.push(hex(self.cur.finish()));
        }
        self.chunks
    }
}

/// Compares the first `len` bytes of `path` with `expected`; returns the indexes
/// of mismatching chunks. Missing bytes (a short file) count as mismatches.
pub fn mismatches(path: &Path, len: u64, expected: &Chunks) -> io::Result<Vec<usize>> {
    if expected.algorithm != CHECKSUM_ALGORITHM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown checksum algorithm {:?}", expected.algorithm),
        ));
    }
    let file_len = std::fs::metadata(path)?.len();
    let cs = expected.chunk_size.max(1);
    let have = of_file(path, len.min(file_len), cs)?;
    let want_chunks = len.div_ceil(cs) as usize;
    let mut bad = Vec::new();
    for i in 0..want_chunks.max(expected.sums.len()) {
        if have.sums.get(i) != expected.sums.get(i) || i >= want_chunks {
            bad.push(i);
        }
    }
    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summer_matches_bytes_and_extend_matches_full() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let mut s = Summer::new(64);
        s.update(&data[..100]);
        s.update(&data[100..]);
        assert_eq!(s.finish(), of_bytes(&data, 64));
        let dir = std::env::temp_dir().join(format!("dsr-sum-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        std::fs::write(&p, &data).unwrap();
        let first = of_file(&p, 300, 64).unwrap();
        assert_eq!(first, of_bytes(&data[..300], 64));
        let ext = extend(&p, &first, 300, 1000).unwrap();
        assert_eq!(ext, of_bytes(&data, 64));
        assert!(mismatches(&p, 1000, &ext).unwrap().is_empty());
        let mut bad = data.clone();
        bad[200] ^= 1;
        std::fs::write(&p, &bad).unwrap();
        assert_eq!(mismatches(&p, 1000, &ext).unwrap(), vec![3]);
        std::fs::write(&p, &data[..900]).unwrap();
        assert_eq!(mismatches(&p, 1000, &ext).unwrap(), vec![14, 15]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
