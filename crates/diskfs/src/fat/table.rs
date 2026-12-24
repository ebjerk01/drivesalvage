// SPDX-License-Identifier: GPL-3.0-or-later
//! The File Allocation Table, read lazily from every copy on the volume.
//!
//! Provenance: original code. Entry widths and values are from the Microsoft
//! "FAT32 File System Specification" (fatgen103, v1.03, 2000), sections "FAT
//! Data Structure" and "FAT Type Determination" (FAT12 entries are 12 bits
//! packed in pairs, FAT16 16 bits, FAT32 the low 28 bits of 32), and from the
//! Microsoft "exFAT file system specification" (2019), section 4 (32-bit
//! entries; 0xFFFFFFF7 bad, 0xFFFFFFFF end of chain).
//!
//! Each copy is read in pages; a page whose sectors are all rescued in the
//! first (active) copy is used as is, otherwise every sector is taken from
//! the first copy that has it rescued. Entries in sectors no copy has are
//! unknown (`None`). The page cache is bounded, so a huge FAT never sits in
//! memory whole. A free entry met while following an in-use chain is looked
//! up in the other copies too (a zeroed but readable FAT sector).

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::rc::Rc;

use drivesalvage_discfs::DiscImage;

/// Bytes per cached page (FAT16/FAT32/exFAT; a FAT12 table is one page).
const PAGE: u64 = 64 << 10;
/// Most pages kept in the cache (16 MiB).
const MAX_PAGES: usize = 256;

/// The entry layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Width {
    /// 12-bit entries.
    Fat12,
    /// 16-bit entries.
    Fat16,
    /// 28-bit entries in 32 bits.
    Fat32,
    /// 32-bit entries (exFAT).
    ExFat,
}

/// What an entry says about its cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Free (FAT; in exFAT the bitmap decides allocation).
    Free,
    /// The next cluster of the chain.
    Cluster(u32),
    /// End of the chain.
    End,
    /// Marked bad.
    Bad,
    /// A value that is not a valid cluster number (reserved or out of range).
    Invalid(u32),
    /// The FAT sector holding the entry was rescued in no copy.
    Unknown,
}

#[derive(Debug)]
struct Page {
    data: Vec<u8>,
    /// Per sector: whether any copy had it.
    known: Vec<bool>,
}

/// A FAT on a volume.
pub(crate) struct FatTable {
    width: Width,
    /// Byte offset of each copy, active copy first.
    copies: Vec<u64>,
    /// Bytes of each copy that hold entries `0..entries`.
    bytes: u64,
    sector: u64,
    entries: u64,
    page: u64,
    cache: HashMap<u64, Rc<Page>>,
    last: Option<(u64, Rc<Page>)>,
    /// Sectors taken from a later copy because the first was not rescued.
    pub(crate) fallback_sectors: u64,
    /// Sectors rescued in no copy.
    pub(crate) unknown_sectors: u64,
    /// Links of in-use chains that were free in the active copy and taken
    /// from a later copy ([`FatTable::next_in_chain`]).
    pub(crate) free_links_from_copy: u64,
    /// Pages loaded (for statistics).
    seen_pages: std::collections::HashSet<u64>,
}

impl FatTable {
    /// A table of `entries` entries (the highest cluster number + 1), with
    /// copies at the given byte offsets (active first), each at most
    /// `copy_bytes` long.
    pub(crate) fn new(
        width: Width,
        copies: Vec<u64>,
        copy_bytes: u64,
        sector: u64,
        entries: u64,
    ) -> Self {
        let need = match width {
            Width::Fat12 => entries.saturating_mul(3).div_ceil(2),
            Width::Fat16 => entries.saturating_mul(2),
            Width::Fat32 | Width::ExFat => entries.saturating_mul(4),
        };
        let bytes = need.min(copy_bytes);
        let sector = sector.max(1);
        let page = if width == Width::Fat12 {
            bytes.div_ceil(sector).max(1) * sector
        } else {
            PAGE.max(sector)
        };
        FatTable {
            width,
            copies,
            bytes,
            sector,
            entries,
            page,
            cache: HashMap::new(),
            last: None,
            fallback_sectors: 0,
            unknown_sectors: 0,
            free_links_from_copy: 0,
            seen_pages: Default::default(),
        }
    }

    /// Number of copies.
    pub(crate) fn copies(&self) -> usize {
        self.copies.len()
    }

    fn load<R: Read + Seek>(&mut self, img: &mut DiscImage<R>, idx: u64) -> Rc<Page> {
        if let Some(p) = self.cache.get(&idx) {
            return p.clone();
        }
        let start = idx * self.page;
        let len = self.page.min(self.bytes.saturating_sub(start));
        let sectors = len.div_ceil(self.sector) as usize;
        let first_time = self.seen_pages.insert(idx);
        let mut page = Page {
            data: vec![0; len as usize],
            known: vec![false; sectors],
        };
        let whole = self
            .copies
            .first()
            .and_then(|&c| img.read_meta(c + start, len).ok());
        if let Some(d) = whole {
            page.data = d;
            page.known.fill(true);
        } else {
            for s in 0..sectors {
                let off = s as u64 * self.sector;
                let n = self.sector.min(len - off);
                for (i, &c) in self.copies.iter().enumerate() {
                    if let Ok(d) = img.read_meta(c + start + off, n) {
                        page.data[off as usize..(off + n) as usize].copy_from_slice(&d);
                        page.known[s] = true;
                        if i > 0 && first_time {
                            self.fallback_sectors += 1;
                        }
                        break;
                    }
                }
                if !page.known[s] && first_time {
                    self.unknown_sectors += 1;
                }
            }
        }
        if self.cache.len() >= MAX_PAGES {
            self.cache.clear();
        }
        let p = Rc::new(page);
        self.cache.insert(idx, p.clone());
        p
    }

    /// The raw entry of cluster `n` (`None` when unknown or out of range).
    pub(crate) fn raw<R: Read + Seek>(&mut self, img: &mut DiscImage<R>, n: u64) -> Option<u32> {
        if n >= self.entries {
            return None;
        }
        let (pos, len) = self.entry_pos(n);
        if pos + len > self.bytes {
            return None;
        }
        let idx = pos / self.page;
        let page = match &self.last {
            Some((i, p)) if *i == idx => p.clone(),
            _ => {
                let p = self.load(img, idx);
                self.last = Some((idx, p.clone()));
                p
            }
        };
        let off = (pos - idx * self.page) as usize;
        let s0 = off / self.sector as usize;
        let s1 = (off + len as usize - 1) / self.sector as usize;
        if !page.known.get(s0).copied().unwrap_or(false)
            || !page.known.get(s1).copied().unwrap_or(false)
        {
            return None;
        }
        let b = page.data.get(off..off + len as usize)?;
        Some(self.decode(n, b))
    }

    /// Byte position and length of cluster `n`'s entry in a copy.
    fn entry_pos(&self, n: u64) -> (u64, u64) {
        match self.width {
            Width::Fat12 => (n + n / 2, 2),
            Width::Fat16 => (n * 2, 2),
            Width::Fat32 | Width::ExFat => (n * 4, 4),
        }
    }

    fn decode(&self, n: u64, b: &[u8]) -> u32 {
        match self.width {
            Width::Fat12 => {
                let v = u16::from_le_bytes([b[0], b[1]]);
                u32::from(if n % 2 == 1 { v >> 4 } else { v & 0x0FFF })
            }
            Width::Fat16 => u32::from(u16::from_le_bytes([b[0], b[1]])),
            Width::Fat32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & 0x0FFF_FFFF,
            Width::ExFat => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        }
    }

    /// The raw entry of cluster `n` in copy `copy` alone (not cached; `None`
    /// when unreadable or out of range).
    fn raw_in_copy<R: Read + Seek>(
        &self,
        img: &mut DiscImage<R>,
        copy: usize,
        n: u64,
    ) -> Option<u32> {
        if n >= self.entries {
            return None;
        }
        let (pos, len) = self.entry_pos(n);
        if pos + len > self.bytes {
            return None;
        }
        let base = *self.copies.get(copy)?;
        let b = img.read_meta(base + pos, len).ok()?;
        (b.len() as u64 == len).then(|| self.decode(n, &b))
    }

    /// What the entry of cluster `n` of an in-use chain says. A chain never
    /// runs into a free cluster, so a free entry in the active copy is a
    /// damaged FAT (zeroed sectors read back fine and are not "unrescued"):
    /// then a later copy that has a cluster or an end of chain there is
    /// believed, and counted in `free_links_from_copy`.
    pub(crate) fn next_in_chain<R: Read + Seek>(
        &mut self,
        img: &mut DiscImage<R>,
        n: u64,
        max: u64,
    ) -> Next {
        let first = self.next(img, n, max);
        if first != Next::Free {
            return first;
        }
        for copy in 1..self.copies.len() {
            if let Some(v) = self.raw_in_copy(img, copy, n) {
                let alt = self.classify(v, max);
                if matches!(alt, Next::Cluster(_) | Next::End) {
                    self.free_links_from_copy += 1;
                    return alt;
                }
            }
        }
        Next::Free
    }

    fn classify(&self, v: u32, max: u64) -> Next {
        let (bad, eoc) = match self.width {
            Width::Fat12 => (0xFF7, 0xFF8),
            Width::Fat16 => (0xFFF7, 0xFFF8),
            Width::Fat32 => (0x0FFF_FFF7, 0x0FFF_FFF8),
            Width::ExFat => (0xFFFF_FFF7, 0xFFFF_FFF8),
        };
        if v == 0 {
            Next::Free
        } else if v == bad {
            Next::Bad
        } else if v >= eoc {
            Next::End
        } else if v >= 2 && u64::from(v) <= max {
            Next::Cluster(v)
        } else {
            Next::Invalid(v)
        }
    }

    /// What the entry of cluster `n` says. `max` is the highest valid
    /// cluster number.
    pub(crate) fn next<R: Read + Seek>(
        &mut self,
        img: &mut DiscImage<R>,
        n: u64,
        max: u64,
    ) -> Next {
        let Some(v) = self.raw(img, n) else {
            return Next::Unknown;
        };
        self.classify(v, max)
    }

    /// Compare the copies where both are rescued: returns (differing
    /// entries, first differing cluster) between copy 0 and each later copy,
    /// summed.
    pub(crate) fn compare<R: Read + Seek>(
        &self,
        img: &mut DiscImage<R>,
        cancel: &dyn Fn() -> bool,
    ) -> (u64, Option<u64>) {
        let (Some(&a), rest) = (self.copies.first(), self.copies.get(1..).unwrap_or(&[])) else {
            return (0, None);
        };
        let unit: u64 = match self.width {
            Width::Fat12 => 3, // two entries per 3 bytes
            Width::Fat16 => 2,
            Width::Fat32 | Width::ExFat => 4,
        };
        let mut diff = 0u64;
        let mut first: Option<u64> = None;
        for &b in rest {
            let mut pos = 0u64;
            while pos < self.bytes {
                if cancel() {
                    return (diff, first);
                }
                let len = (PAGE - PAGE % (unit * self.sector)).min(self.bytes - pos);
                let (Ok(x), Ok(y)) = (img.read_meta(a + pos, len), img.read_meta(b + pos, len))
                else {
                    // Compare sector by sector where both are readable.
                    let mut s = 0;
                    while s < len {
                        let n = (unit * self.sector).min(len - s);
                        if let (Ok(x), Ok(y)) =
                            (img.read_meta(a + pos + s, n), img.read_meta(b + pos + s, n))
                        {
                            count(&x, &y, pos + s, unit, self.width, &mut diff, &mut first);
                        }
                        s += n;
                    }
                    pos += len;
                    continue;
                };
                count(&x, &y, pos, unit, self.width, &mut diff, &mut first);
                pos += len;
            }
        }
        (diff, first)
    }
}

fn count(
    x: &[u8],
    y: &[u8],
    base: u64,
    unit: u64,
    w: Width,
    diff: &mut u64,
    first: &mut Option<u64>,
) {
    if x == y {
        return;
    }
    for (i, (p, q)) in x
        .chunks(unit as usize)
        .zip(y.chunks(unit as usize))
        .enumerate()
    {
        if p != q {
            let byte = base + i as u64 * unit;
            let cluster = match w {
                Width::Fat12 => byte / 3 * 2,
                _ => byte / unit,
            };
            // A FAT12 unit holds two entries; count it once.
            *diff += 1;
            first.get_or_insert(cluster);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_discfs::BadRanges;
    use std::io::Cursor;

    #[test]
    fn fat12_packing_and_fallback() {
        // Two copies of 1024 bytes at 0 and 1024; cluster 2 -> 3, 3 -> EOC,
        // 4 -> 0xABC.
        let mut v = vec![0u8; 2048];
        let mut put = |base: usize, n: usize, val: u16| {
            let pos = base + n + n / 2;
            let cur = u16::from_le_bytes([v[pos], v[pos + 1]]);
            let new = if n % 2 == 1 {
                (cur & 0x000F) | (val << 4)
            } else {
                (cur & 0xF000) | val
            };
            v[pos..pos + 2].copy_from_slice(&new.to_le_bytes());
        };
        for base in [0, 1024] {
            put(base, 2, 3);
            put(base, 3, 0xFFF);
            put(base, 4, 0xABC);
        }
        // Copy 2 differs at cluster 5.
        put(1024, 5, 7);
        let mut img = DiscImage::new(Cursor::new(v), 0, BadRanges::new()).unwrap();
        let mut t = FatTable::new(Width::Fat12, vec![0, 1024], 1024, 512, 600);
        assert_eq!(t.next(&mut img, 2, 599), Next::Cluster(3));
        assert_eq!(t.next(&mut img, 3, 599), Next::End);
        assert_eq!(t.next(&mut img, 4, 599), Next::Invalid(0xABC));
        assert_eq!(t.next(&mut img, 6, 599), Next::Free);
        assert_eq!(t.compare(&mut img, &|| false), (1, Some(4)));
        // First copy's first sector unreadable: read from the second.
        let data = img.inner_mut().get_ref().clone();
        let mut img = DiscImage::new(
            Cursor::new(data),
            0,
            BadRanges::from_ranges([drivesalvage_discfs::ByteRange::new(0, 512)]),
        )
        .unwrap();
        let mut t = FatTable::new(Width::Fat12, vec![0, 1024], 1024, 512, 600);
        assert_eq!(t.next(&mut img, 2, 599), Next::Cluster(3));
        assert_eq!(t.next(&mut img, 5, 599), Next::Cluster(7));
        assert_eq!(t.fallback_sectors, 1);
    }
}
