// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only access to a disc image of 2048-byte sectors, and the map of areas
//! that were not rescued.
//!
//! Provenance: original code. The meaning of mapfile blocks (only `+` blocks hold
//! rescued data) is from the GNU ddrescue manual, version 1.30, chapter 8, via
//! `drivesalvage-image`.
//!
//! Every position in this module is a byte offset on the *disc*: byte 0 is the
//! first byte of logical sector 0, which sits at `offset` in the image file (so a
//! track that starts inside a larger image can be read in place).

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_image::mapfile::{BlockStatus, Mapfile};
use serde::Serialize;

/// Bytes per logical sector of the image (ECMA-119 6.1.2 / ECMA-130 data mode 1
/// user data; DVD and BD sectors also carry 2048 user bytes).
pub const SECTOR: u64 = 2048;

/// Largest single metadata read. Bounds allocations driven by garbage sizes.
pub const MAX_METADATA_READ: u64 = 16 << 20;

/// A half-open byte range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ByteRange {
    /// First byte.
    pub start: u64,
    /// One past the last byte.
    pub end: u64,
}

impl ByteRange {
    /// A range; `end` is clamped to be at least `start`.
    pub fn new(start: u64, end: u64) -> Self {
        ByteRange {
            start,
            end: end.max(start),
        }
    }

    /// Number of bytes.
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    /// Whether the range is empty.
    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }

    /// First sector touched.
    pub fn first_sector(&self) -> u64 {
        self.start / SECTOR
    }

    /// Number of sectors touched.
    pub fn sectors(&self) -> u64 {
        if self.is_empty() {
            0
        } else {
            (self.end - 1) / SECTOR - self.start / SECTOR + 1
        }
    }
}

/// Sorted, merged, non-overlapping byte ranges on the disc that hold no rescued
/// data (unknown or bad).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BadRanges {
    ranges: Vec<ByteRange>,
}

impl BadRanges {
    /// No bad areas.
    pub fn new() -> Self {
        Self::default()
    }

    /// From arbitrary (unsorted, overlapping) ranges.
    pub fn from_ranges(it: impl IntoIterator<Item = ByteRange>) -> Self {
        let mut v: Vec<ByteRange> = it.into_iter().filter(|r| !r.is_empty()).collect();
        v.sort();
        let mut out: Vec<ByteRange> = Vec::with_capacity(v.len());
        for r in v {
            match out.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => out.push(r),
            }
        }
        BadRanges { ranges: out }
    }

    /// Bad sectors given as `(first sector, count)` pairs; for tests and callers
    /// that think in sectors.
    pub fn from_sectors(it: impl IntoIterator<Item = (u64, u64)>) -> Self {
        Self::from_ranges(it.into_iter().map(|(s, n)| {
            ByteRange::new(
                s.saturating_mul(SECTOR),
                s.saturating_add(n).saturating_mul(SECTOR),
            )
        }))
    }

    /// From a ddrescue mapfile of the image file. Every block that is not
    /// finished (`+`) is bad, and so is everything outside the mapfile's domain.
    /// `offset` is the image-file position of disc byte 0.
    pub fn from_mapfile(map: &Mapfile, offset: u64) -> Self {
        let to_disc = |p: u64| p.saturating_sub(offset);
        let mut v = Vec::new();
        if map.blocks.is_empty() {
            v.push(ByteRange::new(0, u64::MAX));
        } else {
            if map.domain_start() > offset {
                v.push(ByteRange::new(0, to_disc(map.domain_start())));
            }
            for b in &map.blocks {
                if b.status != BlockStatus::Finished && b.end() > offset {
                    v.push(ByteRange::new(to_disc(b.pos), to_disc(b.end())));
                }
            }
            v.push(ByteRange::new(to_disc(map.domain_end()), u64::MAX));
        }
        Self::from_ranges(v)
    }

    /// Add one range.
    pub fn add(&mut self, r: ByteRange) {
        let mut v = std::mem::take(&mut self.ranges);
        v.push(r);
        *self = Self::from_ranges(v);
    }

    /// The ranges, sorted and merged.
    pub fn ranges(&self) -> &[ByteRange] {
        &self.ranges
    }

    /// The parts of `[start, end)` that are bad.
    pub fn intersect(&self, start: u64, end: u64) -> Vec<ByteRange> {
        if start >= end {
            return Vec::new();
        }
        // First range that ends after `start`.
        let i = self.ranges.partition_point(|r| r.end <= start);
        self.ranges[i..]
            .iter()
            .take_while(|r| r.start < end)
            .map(|r| ByteRange::new(r.start.max(start), r.end.min(end)))
            .collect()
    }

    /// Whether any byte of `[start, end)` is bad.
    pub fn overlaps(&self, start: u64, end: u64) -> bool {
        let i = self.ranges.partition_point(|r| r.end <= start);
        self.ranges
            .get(i)
            .is_some_and(|r| r.start < end && start < end)
    }

    /// Bad bytes within `[0, limit)`.
    pub fn total_below(&self, limit: u64) -> u64 {
        self.intersect(0, limit).iter().map(ByteRange::len).sum()
    }
}

/// Why a metadata read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// Some bytes lie in areas the mapfile marks as not rescued.
    Bad(Vec<ByteRange>),
    /// The read extends past the end of the image.
    OutOfImage {
        /// Disc position asked for.
        pos: u64,
        /// Bytes asked for.
        len: u64,
        /// Disc bytes the image holds.
        size: u64,
    },
    /// Larger than [`MAX_METADATA_READ`]; almost certainly a garbage length.
    TooLarge(u64),
    /// The image could not be read.
    Io(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Bad(r) => {
                let first = r.first().map_or(0, ByteRange::first_sector);
                let n: u64 = r.iter().map(ByteRange::sectors).sum();
                write!(
                    f,
                    "unreadable: {n} sector(s) from sector {first} not rescued"
                )
            }
            ReadError::OutOfImage { pos, len, size } => write!(
                f,
                "bytes {pos}..{} lie past the end of the image ({size} bytes)",
                pos.saturating_add(*len)
            ),
            ReadError::TooLarge(n) => {
                write!(f, "refusing a {n}-byte metadata read (corrupt size?)")
            }
            ReadError::Io(e) => write!(f, "read error: {e}"),
        }
    }
}

/// A disc image opened for reading, with its bad areas.
#[derive(Debug)]
pub struct DiscImage<R> {
    inner: R,
    offset: u64,
    size: u64,
    bad: BadRanges,
}

impl<R: Read + Seek> DiscImage<R> {
    /// Wrap an image. `offset` is the image position of disc byte 0. `bad` is in
    /// disc positions (see [`BadRanges::from_mapfile`]).
    pub fn new(mut inner: R, offset: u64, bad: BadRanges) -> io::Result<Self> {
        let len = inner.seek(SeekFrom::End(0))?;
        Ok(DiscImage {
            inner,
            offset,
            size: len.saturating_sub(offset),
            bad,
        })
    }

    /// Disc bytes available in the image.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Whole sectors available in the image.
    pub fn sectors(&self) -> u64 {
        self.size / SECTOR
    }

    /// Image-file position of disc byte 0.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// The underlying reader (for a raw CD view, its sector kinds).
    pub fn inner_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// The underlying reader, giving up the image (an encrypted volume's
    /// decrypted view is built over it, `drivesalvage-unlock`).
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// The bad areas from the mapfile.
    pub fn bad(&self) -> &BadRanges {
        &self.bad
    }

    /// Every byte of `[start, end)` that holds no rescued data: the mapfile's bad
    /// areas plus anything past the end of the image.
    pub fn bad_in(&self, start: u64, end: u64) -> Vec<ByteRange> {
        let mut v = self.bad.intersect(start, end.min(self.size));
        if end > self.size {
            v.push(ByteRange::new(start.max(self.size), end));
            v = BadRanges::from_ranges(v).ranges;
        }
        v
    }

    /// Read `len` bytes of metadata at disc position `pos`. Fails unless every
    /// byte was rescued and lies inside the image.
    pub fn read_meta(&mut self, pos: u64, len: u64) -> Result<Vec<u8>, ReadError> {
        if len > MAX_METADATA_READ {
            return Err(ReadError::TooLarge(len));
        }
        let end = pos.checked_add(len).ok_or(ReadError::OutOfImage {
            pos,
            len,
            size: self.size,
        })?;
        if end > self.size {
            return Err(ReadError::OutOfImage {
                pos,
                len,
                size: self.size,
            });
        }
        let bad = self.bad.intersect(pos, end);
        if !bad.is_empty() {
            return Err(ReadError::Bad(bad));
        }
        let mut buf = vec![0u8; len as usize];
        self.read_raw(pos, &mut buf)
            .map_err(|e| ReadError::Io(e.to_string()))?;
        Ok(buf)
    }

    /// Read whole sectors of metadata.
    pub fn read_sectors(&mut self, lba: u64, count: u64) -> Result<Vec<u8>, ReadError> {
        let pos = lba
            .checked_mul(SECTOR)
            .ok_or(ReadError::TooLarge(u64::MAX))?;
        self.read_meta(pos, count.saturating_mul(SECTOR))
    }

    /// Read bytes regardless of the mapfile (for extraction; the caller zeroes the
    /// bad parts). Fails past the end of the image.
    pub fn read_raw(&mut self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = pos.saturating_add(buf.len() as u64);
        if end > self.size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past the end of the image",
            ));
        }
        let file_pos = pos
            .checked_add(self.offset)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "position overflow"))?;
        self.inner.seek(SeekFrom::Start(file_pos))?;
        self.inner.read_exact(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_image::mapfile::Mapfile;
    use std::io::Cursor;

    #[test]
    fn ranges_merge_and_intersect() {
        let b = BadRanges::from_ranges([
            ByteRange::new(100, 200),
            ByteRange::new(150, 300),
            ByteRange::new(300, 310),
            ByteRange::new(500, 600),
            ByteRange::new(7, 7),
        ]);
        assert_eq!(
            b.ranges(),
            &[ByteRange::new(100, 310), ByteRange::new(500, 600)]
        );
        assert_eq!(
            b.intersect(0, 550),
            vec![ByteRange::new(100, 310), ByteRange::new(500, 550)]
        );
        assert!(b.intersect(310, 500).is_empty());
        assert!(b.overlaps(309, 310));
        assert!(!b.overlaps(310, 500));
        assert!(!b.overlaps(5, 5));
        assert_eq!(b.total_below(550), 260);
    }

    #[test]
    fn mapfile_non_finished_and_outside_domain_are_bad() {
        let m = Mapfile::parse(
            "0x0 + 1\n0x0 0x1000 +\n0x1000 0x800 -\n0x1800 0x800 ?\n0x2000 0x1000 +\n",
        )
        .unwrap();
        let b = BadRanges::from_mapfile(&m, 0);
        assert_eq!(
            b.ranges(),
            &[
                ByteRange::new(0x1000, 0x2000),
                ByteRange::new(0x3000, u64::MAX)
            ]
        );
        // With the disc starting 0x800 into the image file.
        let b = BadRanges::from_mapfile(&m, 0x800);
        assert_eq!(b.ranges()[0], ByteRange::new(0x800, 0x1800));
    }

    #[test]
    fn metadata_reads_refuse_bad_and_out_of_range() {
        let data: Vec<u8> = (0..(4 * SECTOR)).map(|i| (i / SECTOR) as u8).collect();
        let mut img =
            DiscImage::new(Cursor::new(data), SECTOR, BadRanges::from_sectors([(1, 1)])).unwrap();
        assert_eq!(img.sectors(), 3);
        assert_eq!(img.read_sectors(0, 1).unwrap()[0], 1);
        assert!(matches!(img.read_sectors(1, 1), Err(ReadError::Bad(_))));
        assert!(matches!(img.read_sectors(0, 2), Err(ReadError::Bad(_))));
        assert!(matches!(
            img.read_sectors(3, 1),
            Err(ReadError::OutOfImage { .. })
        ));
        assert!(matches!(
            img.read_sectors(u64::MAX, 1),
            Err(ReadError::TooLarge(_))
        ));
        assert_eq!(
            img.bad_in(0, 5 * SECTOR),
            vec![
                ByteRange::new(SECTOR, 2 * SECTOR),
                ByteRange::new(3 * SECTOR, 5 * SECTOR)
            ]
        );
        assert_eq!(ByteRange::new(2047, 2049).sectors(), 2);
    }
}
