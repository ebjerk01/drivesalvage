// SPDX-License-Identifier: GPL-3.0-or-later
//! The encrypted source (a byte range of an image, with the ranges that were
//! never rescued) and the decrypted, read-only view over it.
//!
//! Provenance: original code (no format knowledge). The view is `Read + Seek`
//! so `drivesalvage-discfs`'s `DiscImage` and every reader above it work
//! unchanged; its bad ranges ([`View::bad`]) are the source's unreadable
//! sectors mapped through the volume layout, widened to whole encryption
//! units, so damaged ciphertext is never presented as data.

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_discfs::{BadRanges, ByteRange};

use crate::cipher::SectorCipher;
use crate::Unlocked;

/// Decrypted bytes cached per read (a multiple of every unit size).
const CHUNK: u64 = 64 << 10;
/// Largest metadata read from a source (bounds allocations from garbage).
pub const MAX_READ: usize = 64 << 20;

/// Why a source read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SrcError {
    /// Part of the range was never rescued (or lies past the end).
    Unreadable { off: u64, len: u64 },
    /// An I/O error.
    Io(String),
}

impl std::fmt::Display for SrcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SrcError::Unreadable { off, len } => {
                write!(
                    f,
                    "{len} bytes at offset {off} are unreadable in the source"
                )
            }
            SrcError::Io(e) => write!(f, "read error: {e}"),
        }
    }
}

/// The encrypted volume: bytes `[base, base + len)` of `inner`, with the
/// areas that hold no rescued data.
pub struct Source<R> {
    inner: R,
    base: u64,
    len: u64,
    /// Relative to `base`.
    bad: BadRanges,
}

impl<R: Read + Seek> Source<R> {
    /// The volume at `base` (to the end of `inner`, or `len` bytes when
    /// given). `bad` is in `inner`'s positions (as a mapfile gives them).
    pub fn new(mut inner: R, base: u64, len: Option<u64>, bad: &BadRanges) -> io::Result<Self> {
        let total = inner.seek(SeekFrom::End(0))?;
        let avail = total.saturating_sub(base);
        let len = len.map_or(avail, |l| l.min(avail));
        let end = base.saturating_add(len);
        let rel = BadRanges::from_ranges(
            bad.intersect(base, end)
                .into_iter()
                .map(|r| ByteRange::new(r.start - base, r.end - base)),
        );
        Ok(Source {
            inner,
            base,
            len,
            bad: rel,
        })
    }

    /// Volume bytes available.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the volume is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Where the volume starts in the underlying reader.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Unreadable areas, relative to the volume start.
    pub fn bad(&self) -> &BadRanges {
        &self.bad
    }

    /// Whether every byte of `[off, off + n)` was rescued and is present.
    pub fn readable(&self, off: u64, n: u64) -> bool {
        match off.checked_add(n) {
            Some(end) => end <= self.len && !self.bad.overlaps(off, end),
            None => false,
        }
    }

    /// Read `n` bytes of metadata at `off`; fails unless all were rescued.
    pub fn read(&mut self, off: u64, n: usize) -> Result<Vec<u8>, SrcError> {
        if n > MAX_READ || !self.readable(off, n as u64) {
            return Err(SrcError::Unreadable { off, len: n as u64 });
        }
        let mut v = vec![0u8; n];
        self.read_raw(off, &mut v)
            .map_err(|e| SrcError::Io(e.to_string()))?;
        Ok(v)
    }

    /// Read bytes regardless of the bad map; bytes past the end are zero.
    pub fn read_raw(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let have = self.len.saturating_sub(off).min(buf.len() as u64) as usize;
        buf[have..].fill(0);
        if have == 0 {
            return Ok(());
        }
        self.inner.seek(SeekFrom::Start(self.base + off))?;
        self.inner.read_exact(&mut buf[..have])
    }

    /// The reader back.
    pub fn into_inner(self) -> R {
        self.inner
    }
}

/// What a span of the decrypted volume is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// Ciphertext at source offset `src`; the unit at index `k` of the region
    /// has IV/tweak number `iv + k * iv_step`.
    Crypt { src: u64, iv: u64, iv_step: u64 },
    /// Stored unencrypted at source offset `src`.
    Plain { src: u64 },
    /// Reads as zeros (metadata the volume hides).
    Zero,
}

/// A span of the decrypted volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// First decrypted byte.
    pub plain: u64,
    /// Bytes.
    pub len: u64,
    /// Where they come from.
    pub kind: RegionKind,
}

/// An unlocked volume: its layout and the keyed cipher (no source attached).
#[derive(Debug)]
pub struct Volume {
    /// What was unlocked (no secrets).
    pub info: Unlocked,
    pub(crate) cipher: SectorCipher,
    /// Bytes per encryption unit.
    pub(crate) unit: u64,
    /// Decrypted size.
    pub(crate) size: u64,
    /// Sorted, covering `[0, size)`; `Crypt` regions start on unit
    /// boundaries.
    pub(crate) regions: Vec<Region>,
}

impl Volume {
    /// Decrypted size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The layout.
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// Decrypted bytes that cannot be trusted: source bytes that were never
    /// rescued, widened to whole encryption units where they are ciphertext.
    pub fn plain_bad(&self, src_bad: &BadRanges, src_len: u64) -> BadRanges {
        let mut out = Vec::new();
        let mut add = |r: &Region, src: u64, widen: bool| {
            let end = src.saturating_add(r.len);
            let mut bads = src_bad.intersect(src, end);
            if end > src_len {
                bads.push(ByteRange::new(src.max(src_len), end));
            }
            for b in bads {
                let mut s = r.plain + (b.start - src);
                let mut e = r.plain + (b.end - src);
                if widen {
                    s = r.plain + (s - r.plain) / self.unit * self.unit;
                    e = (r.plain + (e - r.plain).div_ceil(self.unit) * self.unit)
                        .min(r.plain + r.len);
                }
                out.push(ByteRange::new(s, e));
            }
        };
        for r in &self.regions {
            match r.kind {
                RegionKind::Crypt { src, .. } => add(r, src, true),
                RegionKind::Plain { src } => add(r, src, false),
                RegionKind::Zero => {}
            }
        }
        BadRanges::from_ranges(out)
    }
}

/// The decrypted volume, read-only, as `Read + Seek`. Unrescued sectors read
/// as zeros and are listed in [`View::bad`].
pub struct View<R> {
    src: Source<R>,
    vol: Volume,
    bad: BadRanges,
    pos: u64,
    cache_at: u64,
    cache: Vec<u8>,
    scratch: Vec<u8>,
    raw: Vec<u8>,
}

impl<R> std::fmt::Debug for View<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("info", &self.vol.info)
            .field("size", &self.vol.size)
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek> View<R> {
    /// Decrypt `src` with `vol`.
    pub fn new(src: Source<R>, vol: Volume) -> Self {
        let bad = vol.plain_bad(src.bad(), src.len());
        View {
            src,
            vol,
            bad,
            pos: 0,
            cache_at: u64::MAX,
            cache: Vec::new(),
            scratch: Vec::new(),
            raw: Vec::new(),
        }
    }

    /// Decrypted size.
    pub fn size(&self) -> u64 {
        self.vol.size
    }

    /// Decrypted bytes that are unreadable (from the source's bad areas).
    pub fn bad(&self) -> &BadRanges {
        &self.bad
    }

    /// What was unlocked.
    pub fn info(&self) -> &Unlocked {
        &self.vol.info
    }

    /// The source back (the keys are dropped).
    pub fn into_source(self) -> Source<R> {
        self.src
    }

    fn fill(&mut self, at: u64) -> io::Result<()> {
        let start = at / CHUNK * CHUNK;
        if self.cache_at == start {
            return Ok(());
        }
        self.cache_at = u64::MAX;
        let end = (start + CHUNK).min(self.vol.size);
        self.cache.clear();
        self.cache.resize((end - start) as usize, 0);
        let mut p = start;
        while p < end {
            let Some(r) = self
                .vol
                .regions
                .iter()
                .find(|r| r.plain <= p && p < r.plain + r.len)
                .copied()
            else {
                // Not covered: zeros (and bad, see plain_bad callers).
                break;
            };
            let seg_end = end.min(r.plain + r.len);
            let lo = (p - start) as usize;
            let hi = (seg_end - start) as usize;
            match r.kind {
                RegionKind::Zero => self.cache[lo..hi].fill(0),
                RegionKind::Plain { src } => {
                    let s = src + (p - r.plain);
                    self.src.read_raw(s, &mut self.cache[lo..hi])?;
                    for b in self.src.bad.intersect(s, s + (hi - lo) as u64) {
                        let a = lo + (b.start - s) as usize;
                        let z = lo + (b.end - s) as usize;
                        self.cache[a..z].fill(0);
                    }
                }
                RegionKind::Crypt { src, iv, iv_step } => {
                    let s = src + (p - r.plain);
                    let unit = self.vol.unit as usize;
                    self.raw.clear();
                    self.raw.resize(hi - lo, 0);
                    self.src.read_raw(s, &mut self.raw)?;
                    let first = (p - r.plain) / self.vol.unit;
                    for (k, ch) in self.raw.chunks_mut(unit).enumerate() {
                        let so = s + (k * unit) as u64;
                        let ok = ch.len() == unit && self.src.readable(so, unit as u64);
                        if ok {
                            let n = iv.wrapping_add((first + k as u64).wrapping_mul(iv_step));
                            self.vol.cipher.decrypt(n, ch, &mut self.scratch);
                        } else {
                            ch.fill(0);
                        }
                    }
                    self.cache[lo..hi].copy_from_slice(&self.raw);
                }
            }
            p = seg_end;
        }
        self.cache_at = start;
        Ok(())
    }
}

impl<R: Read + Seek> Read for View<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.vol.size || buf.is_empty() {
            return Ok(0);
        }
        self.fill(self.pos)?;
        let off = (self.pos - self.cache_at) as usize;
        let n = buf.len().min(self.cache.len() - off);
        buf[..n].copy_from_slice(&self.cache[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for View<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.vol.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.pos = p;
        Ok(p)
    }
}
