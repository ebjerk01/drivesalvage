// SPDX-License-Identifier: GPL-3.0-or-later
//! Random-access input and streamed output for the media repairs.
//!
//! Video files are often larger than memory is willing to hold, so the
//! container repairs ([`crate::bmff`], [`crate::mpegts`], [`crate::wav`],
//! [`crate::aiff`], [`crate::avi`]) read through [`ReadAt`] and describe their
//! output as a [`Plan`]: new bytes (headers, rebuilt indexes) interleaved with
//! byte ranges copied from the input. The plan is then written in one pass
//! ([`Plan::write_to`]) or, for small files analysed in memory, collected
//! ([`Plan::to_vec`]).
//!
//! Provenance: original code (no format knowledge).

use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// A byte source read at arbitrary offsets.
pub trait ReadAt {
    /// Total length in bytes.
    fn size(&self) -> u64;
    /// Read into `buf` from `off`; returns how many bytes were read (fewer
    /// than `buf.len()` only at the end of the source).
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize>;
}

impl ReadAt for [u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let Ok(o) = usize::try_from(off) else {
            return Ok(0);
        };
        if o >= self.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.len() - o);
        buf[..n].copy_from_slice(&self[o..o + n]);
        Ok(n)
    }
}

impl ReadAt for &[u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        (**self).read_at(off, buf)
    }
}

impl ReadAt for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.as_slice().read_at(off, buf)
    }
}

/// A regular file opened for reading.
#[derive(Debug)]
pub struct FileAt {
    f: File,
    len: u64,
}

impl FileAt {
    /// Wrap an open file (its length is taken now).
    pub fn new(f: File) -> io::Result<Self> {
        let len = f.metadata()?.len();
        Ok(FileAt { f, len })
    }
}

impl ReadAt for FileAt {
    fn size(&self) -> u64 {
        self.len
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            let n = read_file_at(&self.f, &mut buf[done..], off + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }
}

#[cfg(unix)]
fn read_file_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    loop {
        match f.read_at(buf, off) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            r => return r,
        }
    }
}

#[cfg(windows)]
fn read_file_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    f.seek_read(buf, off)
}

#[cfg(not(any(unix, windows)))]
fn read_file_at(_f: &File, _buf: &mut [u8], _off: u64) -> io::Result<usize> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "positioned reads are not supported on this platform",
    ))
}

/// Read `len` bytes at `off` (fewer at the end of the source).
pub fn read_vec(src: &dyn ReadAt, off: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0u8; len];
    let n = src.read_at(off, &mut v)?;
    v.truncate(n);
    Ok(v)
}

/// A sequential reader over a [`ReadAt`] with a sliding window, for scans.
pub struct Window<'a> {
    src: &'a dyn ReadAt,
    /// Source offset of `buf[0]`.
    base: u64,
    buf: Vec<u8>,
    cap: usize,
}

impl<'a> Window<'a> {
    /// A window of `cap` bytes (at least 64 KiB).
    pub fn new(src: &'a dyn ReadAt, cap: usize) -> Self {
        Window {
            src,
            base: 0,
            buf: Vec::new(),
            cap: cap.max(1 << 16),
        }
    }

    /// The bytes `[off, off + n)` when they are inside the source (`n` at
    /// most half the window). Short at the end of the source.
    pub fn get(&mut self, off: u64, n: usize) -> io::Result<&[u8]> {
        let n = n.min(self.cap / 2);
        let have = off >= self.base && off + n as u64 <= self.base + self.buf.len() as u64;
        let at_end = off >= self.base
            && self.base + self.buf.len() as u64 >= self.src.size()
            && off <= self.base + self.buf.len() as u64;
        if !have && !at_end {
            self.base = off;
            self.buf.resize(self.cap, 0);
            let got = self.src.read_at(off, &mut self.buf)?;
            self.buf.truncate(got);
        }
        let s = usize::try_from(off - self.base).unwrap_or(usize::MAX);
        let s = s.min(self.buf.len());
        let e = (s + n).min(self.buf.len());
        Ok(&self.buf[s..e])
    }
}

/// One piece of an output file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// New bytes.
    Bytes(Vec<u8>),
    /// `len` bytes copied from the input at `offset`.
    Copy {
        /// Input offset.
        offset: u64,
        /// Length.
        len: u64,
    },
    /// `len` copies of `byte` (silence in 8-bit PCM is 0x80).
    Fill {
        /// The byte.
        byte: u8,
        /// Length.
        len: u64,
    },
}

/// An output file as new bytes and copied input ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The pieces in order.
    pub pieces: Vec<Piece>,
}

impl Plan {
    /// Append new bytes.
    pub fn bytes(&mut self, b: Vec<u8>) {
        if b.is_empty() {
            return;
        }
        if let Some(Piece::Bytes(l)) = self.pieces.last_mut() {
            l.extend_from_slice(&b);
            return;
        }
        self.pieces.push(Piece::Bytes(b));
    }

    /// Append an input range (merged with the previous one when adjacent).
    pub fn copy(&mut self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        if let Some(Piece::Copy { offset: o, len: l }) = self.pieces.last_mut() {
            if *o + *l == offset {
                *l += len;
                return;
            }
        }
        self.pieces.push(Piece::Copy { offset, len });
    }

    /// Append `len` copies of `byte`.
    pub fn fill(&mut self, byte: u8, len: u64) {
        if len > 0 {
            self.pieces.push(Piece::Fill { byte, len });
        }
    }

    /// Output length.
    pub fn len(&self) -> u64 {
        self.pieces
            .iter()
            .map(|p| match p {
                Piece::Bytes(b) => b.len() as u64,
                Piece::Copy { len, .. } | Piece::Fill { len, .. } => *len,
            })
            .sum()
    }

    /// Whether the output is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Write the output; `cancel` is checked between blocks. Returns the
    /// bytes written. Input that ends early is an error.
    pub fn write_to(
        &self,
        src: &dyn ReadAt,
        w: &mut dyn Write,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<u64> {
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        for p in &self.pieces {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            match p {
                Piece::Bytes(b) => {
                    w.write_all(b)?;
                    total += b.len() as u64;
                }
                Piece::Copy { offset, len } => {
                    let mut done = 0u64;
                    while done < *len {
                        if cancelled() {
                            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                        }
                        let n = (buf.len() as u64).min(len - done) as usize;
                        let got = src.read_at(offset + done, &mut buf[..n])?;
                        if got < n {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                format!("input ends before byte {}", offset + done + got as u64),
                            ));
                        }
                        w.write_all(&buf[..n])?;
                        done += n as u64;
                    }
                    total += len;
                }
                Piece::Fill { byte, len } => {
                    let chunk = vec![*byte; (*len).min(1 << 20) as usize];
                    let mut done = 0u64;
                    while done < *len {
                        let n = (chunk.len() as u64).min(len - done) as usize;
                        w.write_all(&chunk[..n])?;
                        done += n as u64;
                    }
                    total += len;
                }
            }
        }
        Ok(total)
    }

    /// The output collected in memory.
    pub fn to_vec(&self, src: &dyn ReadAt) -> io::Result<Vec<u8>> {
        let mut v = Vec::with_capacity(usize::try_from(self.len()).unwrap_or(0).min(1 << 30));
        self.write_to(src, &mut v, None)?;
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_merges_and_writes() {
        let src: Vec<u8> = (0..100u8).collect();
        let mut p = Plan::default();
        p.bytes(vec![1, 2]);
        p.bytes(vec![3]);
        p.copy(10, 5);
        p.copy(15, 5);
        p.fill(0x80, 3);
        p.copy(0, 0);
        assert_eq!(p.pieces.len(), 3);
        assert_eq!(p.len(), 3 + 10 + 3);
        let v = p.to_vec(&src).unwrap();
        assert_eq!(&v[..3], &[1, 2, 3]);
        assert_eq!(&v[3..13], &src[10..20]);
        assert_eq!(&v[13..], &[0x80; 3]);
        let mut bad = Plan::default();
        bad.copy(95, 10);
        assert!(bad.to_vec(&src).is_err());
    }

    #[test]
    fn window_slides() {
        let src: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let mut w = Window::new(&src, 1 << 16);
        assert_eq!(w.get(5, 3).unwrap(), &[5, 6, 7]);
        assert_eq!(w.get(100_000, 2).unwrap(), &[160, 161]);
        assert_eq!(w.get(199_999, 10).unwrap(), &[63]);
        assert_eq!(w.get(300_000, 10).unwrap(), &[] as &[u8]);
    }
}
