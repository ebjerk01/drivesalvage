// SPDX-License-Identifier: GPL-3.0-or-later
//! NAND geometry, physical addressing, interleave and page layout descriptions.
//!
//! # Provenance
//!
//! - ONFI and JEDEC NAND concepts: a chip holds dies (LUNs), a die holds planes, a
//!   plane holds blocks, a block holds pages; each page has a main (data) area and a
//!   spare (out-of-band) area read together. Multi-plane devices place block b in
//!   plane `b mod planes`, as in ONFI's plane-address bits being the low block bits.
//! - Breeuwsma et al., "Forensic Data Recovery from Flash Memory" (SSDDFJ 2007):
//!   controllers split a page into sectors, each with its own ECC in the spare area,
//!   either next to the sector ("interleaved", also called inline) or collected at the
//!   end of the page ("grouped"); and stripe consecutive writes across chips/planes.
//!
//! Nothing here is specific to one controller. Real layouts that fit neither preset
//! can be described region by region with [`PageLayout::custom`].

use crate::bch::{self, BchCode, BchParams, BitOrder};
use crate::{Error, Result};

/// Physical organisation of the dumped chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Number of chips (chip enables) in the dump.
    pub chips: u32,
    /// Dies (LUNs) per chip.
    pub dies_per_chip: u32,
    /// Planes per die.
    pub planes_per_die: u32,
    /// Blocks per plane.
    pub blocks_per_plane: u32,
    /// Pages per block.
    pub pages_per_block: u32,
    /// Main-area bytes per page.
    pub page_size: usize,
    /// Spare-area bytes per page.
    pub spare_size: usize,
}

/// The physical address of one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysPage {
    /// Chip index.
    pub chip: u32,
    /// Die within the chip.
    pub die: u32,
    /// Plane within the die (`block % planes_per_die`).
    pub plane: u32,
    /// Block within the die.
    pub block: u32,
    /// Page within the block.
    pub page: u32,
}

impl Geometry {
    /// Checks that every dimension is non-zero and the dump size fits `usize`.
    pub fn validate(&self) -> Result<()> {
        let dims = [
            ("chips", self.chips),
            ("dies_per_chip", self.dies_per_chip),
            ("planes_per_die", self.planes_per_die),
            ("blocks_per_plane", self.blocks_per_plane),
            ("pages_per_block", self.pages_per_block),
        ];
        for (name, v) in dims {
            if v == 0 {
                return Err(Error::InvalidGeometry(format!("{name} is 0")));
            }
        }
        if self.page_size == 0 {
            return Err(Error::InvalidGeometry("page_size is 0".into()));
        }
        let pages = [
            self.chips,
            self.dies_per_chip,
            self.planes_per_die,
            self.blocks_per_plane,
            self.pages_per_block,
        ]
        .iter()
        .try_fold(1usize, |acc, &v| acc.checked_mul(v as usize));
        match pages.and_then(|p| p.checked_mul(self.raw_page_size())) {
            Some(_) => Ok(()),
            None => Err(Error::InvalidGeometry("dump size overflows".into())),
        }
    }

    /// Bytes per raw page: main plus spare.
    pub fn raw_page_size(&self) -> usize {
        self.page_size + self.spare_size
    }

    /// Blocks per die (all planes).
    pub fn blocks_per_die(&self) -> u32 {
        self.planes_per_die * self.blocks_per_plane
    }

    /// Pages per die.
    pub fn pages_per_die(&self) -> usize {
        self.blocks_per_die() as usize * self.pages_per_block as usize
    }

    /// Pages per chip.
    pub fn pages_per_chip(&self) -> usize {
        self.pages_per_die() * self.dies_per_chip as usize
    }

    /// Pages in the whole dump.
    pub fn total_pages(&self) -> usize {
        self.pages_per_chip() * self.chips as usize
    }

    /// Bytes in the whole dump.
    pub fn total_bytes(&self) -> usize {
        self.total_pages() * self.raw_page_size()
    }

    /// Parallel units (chip, die, plane) that writes can be striped across.
    pub fn units(&self) -> usize {
        (self.chips * self.dies_per_chip * self.planes_per_die) as usize
    }

    /// Page index in dump order: chips in sequence, each chip its dies in sequence,
    /// each die its blocks in sequence (planes alternate block by block).
    pub fn page_index(&self, p: PhysPage) -> usize {
        ((p.chip as usize * self.dies_per_chip as usize + p.die as usize)
            * self.blocks_per_die() as usize
            + p.block as usize)
            * self.pages_per_block as usize
            + p.page as usize
    }

    /// The physical address of the page at dump index `idx`.
    pub fn phys_page(&self, idx: usize) -> PhysPage {
        let ppb = self.pages_per_block as usize;
        let page = (idx % ppb) as u32;
        let rest = idx / ppb;
        let block = (rest % self.blocks_per_die() as usize) as u32;
        let rest = rest / self.blocks_per_die() as usize;
        let die = (rest % self.dies_per_chip as usize) as u32;
        let chip = (rest / self.dies_per_chip as usize) as u32;
        PhysPage {
            chip,
            die,
            plane: block % self.planes_per_die,
            block,
            page,
        }
    }
}

/// Which parallel unit advances fastest when writes are striped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnitOrder {
    /// Consecutive writes go to chip 0, chip 1, ..., then the next die, then the next
    /// plane.
    #[default]
    ChipFirst,
    /// Consecutive writes go to plane 0, plane 1, ..., then the next die, then the next
    /// chip.
    PlaneFirst,
}

/// Striping of a write sequence across chips, dies and planes.
///
/// Write `w` goes to unit `w % units`, as that unit's `w / units`-th page; within a
/// unit, pages fill block after block of that plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Interleave {
    /// Which unit advances fastest.
    pub order: UnitOrder,
}

impl Interleave {
    fn unit(&self, g: &Geometry, u: usize) -> (u32, u32, u32) {
        let (chips, dies, planes) = (
            g.chips as usize,
            g.dies_per_chip as usize,
            g.planes_per_die as usize,
        );
        match self.order {
            UnitOrder::ChipFirst => {
                let chip = u % chips;
                let die = (u / chips) % dies;
                let plane = u / (chips * dies);
                (chip as u32, die as u32, plane as u32)
            }
            UnitOrder::PlaneFirst => {
                let plane = u % planes;
                let die = (u / planes) % dies;
                let chip = u / (planes * dies);
                (chip as u32, die as u32, plane as u32)
            }
        }
    }

    fn unit_index(&self, g: &Geometry, chip: u32, die: u32, plane: u32) -> usize {
        let (chips, dies, planes) = (
            g.chips as usize,
            g.dies_per_chip as usize,
            g.planes_per_die as usize,
        );
        let (chip, die, plane) = (chip as usize, die as usize, plane as usize);
        match self.order {
            UnitOrder::ChipFirst => chip + chips * (die + dies * plane),
            UnitOrder::PlaneFirst => plane + planes * (die + dies * chip),
        }
    }

    /// Where write number `w` lands, or `None` past the end of the dump.
    pub fn phys_of_write(&self, g: &Geometry, w: usize) -> Option<PhysPage> {
        let units = g.units();
        let ppb = g.pages_per_block as usize;
        let (chip, die, plane) = self.unit(g, w % units);
        let s = w / units;
        let bp = s / ppb;
        if bp >= g.blocks_per_plane as usize {
            return None;
        }
        let block = bp as u32 * g.planes_per_die + plane;
        Some(PhysPage {
            chip,
            die,
            plane,
            block,
            page: (s % ppb) as u32,
        })
    }

    /// The write number that lands on `p` (inverse of [`phys_of_write`](Self::phys_of_write)).
    pub fn write_of_phys(&self, g: &Geometry, p: PhysPage) -> usize {
        let units = g.units();
        let bp = (p.block / g.planes_per_die) as usize;
        let s = bp * g.pages_per_block as usize + p.page as usize;
        s * units + self.unit_index(g, p.chip, p.die, p.plane)
    }
}

/// A byte range within a raw page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// Offset from the start of the raw page.
    pub offset: usize,
    /// Length in bytes.
    pub len: usize,
}

impl Span {
    /// A span of `len` bytes at `offset`.
    pub fn new(offset: usize, len: usize) -> Span {
        Span { offset, len }
    }

    /// One past the last byte.
    pub fn end(&self) -> usize {
        self.offset + self.len
    }

    /// The span as a range.
    pub fn range(&self) -> std::ops::Range<usize> {
        self.offset..self.end()
    }
}

/// One ECC chunk: user data and metadata protected together by one BCH codeword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLayout {
    /// User data bytes (a sector).
    pub data: Span,
    /// Metadata bytes (spare-area user bytes, e.g. FTL records); may be empty.
    pub meta: Span,
    /// BCH parity bytes.
    pub parity: Span,
}

/// What a region of a raw page holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// User data of chunk i.
    Data(usize),
    /// Metadata of chunk i.
    Meta(usize),
    /// ECC parity of chunk i.
    Parity(usize),
    /// Not covered by any chunk (left 0xFF by the generator).
    Unused,
}

/// A typed region of a raw page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// What the region holds.
    pub kind: RegionKind,
    /// Where it is.
    pub span: Span,
}

/// How a raw page (main + spare) splits into ECC chunks, and the ECC parameters.
///
/// The page's user data is the concatenation of the chunks' data spans in chunk
/// order; its metadata is the concatenation of their meta spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLayout {
    /// Raw page size this layout is for (main + spare).
    pub raw_page_size: usize,
    /// Chunks in logical order.
    pub chunks: Vec<ChunkLayout>,
    /// BCH parameters shared by every chunk.
    pub ecc: BchParams,
}

impl PageLayout {
    /// Chunks of `data_len + meta_len + parity` bytes laid out back to back from the
    /// start of the page: `D0 M0 P0 D1 M1 P1 ...` ("inline" ECC).
    pub fn interleaved(
        g: &Geometry,
        chunks: usize,
        data_len: usize,
        meta_len: usize,
        ecc: BchParams,
    ) -> Result<PageLayout> {
        let plen = bch::parity_bytes(ecc.m, ecc.t)?;
        let stride = data_len + meta_len + plen;
        let list = (0..chunks)
            .map(|i| {
                let o = i * stride;
                ChunkLayout {
                    data: Span::new(o, data_len),
                    meta: Span::new(o + data_len, meta_len),
                    parity: Span::new(o + data_len + meta_len, plen),
                }
            })
            .collect();
        PageLayout::custom(g.raw_page_size(), list, ecc)
    }

    /// Data chunks back to back in the main area, then in the spare area all metadata
    /// spans, then all parity spans: `D0 D1 .. | M0 M1 .. P0 P1 ..`.
    pub fn grouped(
        g: &Geometry,
        chunks: usize,
        data_len: usize,
        meta_len: usize,
        ecc: BchParams,
    ) -> Result<PageLayout> {
        let plen = bch::parity_bytes(ecc.m, ecc.t)?;
        if chunks * data_len > g.page_size {
            return Err(Error::InvalidLayout(format!(
                "{chunks} x {data_len} data bytes exceed the {}-byte main area",
                g.page_size
            )));
        }
        let spare = g.page_size;
        let list = (0..chunks)
            .map(|i| ChunkLayout {
                data: Span::new(i * data_len, data_len),
                meta: Span::new(spare + i * meta_len, meta_len),
                parity: Span::new(spare + chunks * meta_len + i * plen, plen),
            })
            .collect();
        PageLayout::custom(g.raw_page_size(), list, ecc)
    }

    /// An arbitrary layout; validated.
    pub fn custom(
        raw_page_size: usize,
        chunks: Vec<ChunkLayout>,
        ecc: BchParams,
    ) -> Result<PageLayout> {
        let l = PageLayout {
            raw_page_size,
            chunks,
            ecc,
        };
        l.validate()?;
        Ok(l)
    }

    /// Checks bounds, overlaps, non-empty data, parity length, and that each chunk's
    /// message fits the BCH code length.
    pub fn validate(&self) -> Result<()> {
        if self.chunks.is_empty() {
            return Err(Error::InvalidLayout("no chunks".into()));
        }
        let plen = bch::parity_bytes(self.ecc.m, self.ecc.t)?;
        let pbits = bch::parity_bits(self.ecc.m, self.ecc.t)?;
        let max_bits = (1usize << self.ecc.m) - 1;
        let mut spans = Vec::new();
        for (i, c) in self.chunks.iter().enumerate() {
            if c.data.len == 0 {
                return Err(Error::InvalidLayout(format!("chunk {i} has no data")));
            }
            if c.parity.len != plen {
                return Err(Error::InvalidLayout(format!(
                    "chunk {i} parity is {} bytes, BCH(m={}, t={}) needs {plen}",
                    c.parity.len, self.ecc.m, self.ecc.t
                )));
            }
            let k = 8 * (c.data.len + c.meta.len);
            if k + pbits > max_bits {
                return Err(Error::InvalidLayout(format!(
                    "chunk {i}: {k} message bits + {pbits} parity bits exceed 2^{} - 1",
                    self.ecc.m
                )));
            }
            for s in [c.data, c.meta, c.parity] {
                if s.end() > self.raw_page_size {
                    return Err(Error::InvalidLayout(format!(
                        "chunk {i} region {}..{} is beyond the {}-byte raw page",
                        s.offset,
                        s.end(),
                        self.raw_page_size
                    )));
                }
                if s.len > 0 {
                    spans.push(s);
                }
            }
        }
        spans.sort_by_key(|s| s.offset);
        for w in spans.windows(2) {
            if w[0].end() > w[1].offset {
                return Err(Error::InvalidLayout(format!(
                    "regions {}..{} and {}..{} overlap",
                    w[0].offset,
                    w[0].end(),
                    w[1].offset,
                    w[1].end()
                )));
            }
        }
        Ok(())
    }

    /// User data bytes per page.
    pub fn data_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.data.len).sum()
    }

    /// Metadata bytes per page.
    pub fn meta_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.meta.len).sum()
    }

    /// Bit packing of the ECC.
    pub fn bit_order(&self) -> BitOrder {
        self.ecc.bit_order
    }

    /// Every region of the page in offset order, gaps reported as
    /// [`RegionKind::Unused`].
    pub fn regions(&self) -> Vec<Region> {
        let mut out = Vec::new();
        for (i, c) in self.chunks.iter().enumerate() {
            for (kind, span) in [
                (RegionKind::Data(i), c.data),
                (RegionKind::Meta(i), c.meta),
                (RegionKind::Parity(i), c.parity),
            ] {
                if span.len > 0 {
                    out.push(Region { kind, span });
                }
            }
        }
        out.sort_by_key(|r| r.span.offset);
        let mut full = Vec::with_capacity(out.len() * 2 + 1);
        let mut pos = 0;
        for r in out {
            if r.span.offset > pos {
                full.push(Region {
                    kind: RegionKind::Unused,
                    span: Span::new(pos, r.span.offset - pos),
                });
            }
            pos = r.span.end();
            full.push(r);
        }
        if pos < self.raw_page_size {
            full.push(Region {
                kind: RegionKind::Unused,
                span: Span::new(pos, self.raw_page_size - pos),
            });
        }
        full
    }

    /// Builds the BCH codes for the chunks (one per distinct message length).
    pub fn build_codes(&self) -> Result<ChunkCodes> {
        let mut codes: Vec<BchCode> = Vec::new();
        let mut index = Vec::with_capacity(self.chunks.len());
        for c in &self.chunks {
            let k = 8 * (c.data.len + c.meta.len);
            let pos = match codes.iter().position(|code| code.message_bits() == k) {
                Some(p) => p,
                None => {
                    codes.push(BchCode::new(&self.ecc, k)?);
                    codes.len() - 1
                }
            };
            index.push(pos);
        }
        Ok(ChunkCodes { codes, index })
    }
}

/// The BCH code for each chunk of a [`PageLayout`].
#[derive(Debug, Clone)]
pub struct ChunkCodes {
    codes: Vec<BchCode>,
    index: Vec<usize>,
}

impl ChunkCodes {
    /// The code protecting chunk `i`.
    pub fn for_chunk(&self, i: usize) -> &BchCode {
        &self.codes[self.index[i]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom() -> Geometry {
        Geometry {
            chips: 2,
            dies_per_chip: 2,
            planes_per_die: 2,
            blocks_per_plane: 3,
            pages_per_block: 4,
            page_size: 2048,
            spare_size: 64,
        }
    }

    #[test]
    fn page_index_round_trip() {
        let g = geom();
        g.validate().unwrap();
        assert_eq!(g.total_pages(), 2 * 2 * 2 * 3 * 4);
        for idx in 0..g.total_pages() {
            let p = g.phys_page(idx);
            assert_eq!(p.plane, p.block % 2);
            assert_eq!(g.page_index(p), idx);
        }
    }

    #[test]
    fn interleave_is_a_bijection() {
        let g = geom();
        for order in [UnitOrder::ChipFirst, UnitOrder::PlaneFirst] {
            let il = Interleave { order };
            let mut seen = vec![false; g.total_pages()];
            for w in 0..g.total_pages() {
                let p = il.phys_of_write(&g, w).unwrap();
                assert_eq!(il.write_of_phys(&g, p), w);
                let idx = g.page_index(p);
                assert!(!seen[idx]);
                seen[idx] = true;
            }
            assert!(il.phys_of_write(&g, g.total_pages()).is_none());
        }
        let il = Interleave::default();
        let chips: Vec<u32> = (0..4)
            .map(|w| il.phys_of_write(&g, w).unwrap().chip)
            .collect();
        assert_eq!(chips, [0, 1, 0, 1]);
    }

    #[test]
    fn presets_fit_and_regions_cover_page() {
        let g = geom();
        let ecc = BchParams::new(13, 8);
        let inter = PageLayout::interleaved(&g, 4, 512, 2, ecc).unwrap();
        let grouped = PageLayout::grouped(&g, 4, 512, 2, ecc).unwrap();
        for l in [&inter, &grouped] {
            assert_eq!(l.data_bytes(), 2048);
            assert_eq!(l.meta_bytes(), 8);
            let regions = l.regions();
            assert_eq!(regions.iter().map(|r| r.span.len).sum::<usize>(), 2112);
            let used: usize = regions
                .iter()
                .filter(|r| r.kind != RegionKind::Unused)
                .map(|r| r.span.len)
                .sum();
            assert_eq!(used, 4 * (512 + 2 + 13));
        }
        assert_eq!(inter.chunks[1].data.offset, 527);
        assert_eq!(grouped.chunks[1].parity.offset, 2048 + 8 + 13);
        // Too much parity for the spare area.
        assert!(PageLayout::grouped(&g, 4, 512, 2, BchParams::new(13, 12)).is_err());
        // A 1 KiB sector does not fit an m=13 code.
        assert!(PageLayout::interleaved(&g, 2, 1024, 0, ecc).is_err());
    }

    #[test]
    fn rejects_overlap() {
        let ecc = BchParams::new(13, 8);
        let c0 = ChunkLayout {
            data: Span::new(0, 512),
            meta: Span::new(512, 0),
            parity: Span::new(500, 13),
        };
        assert!(PageLayout::custom(2112, vec![c0], ecc).is_err());
    }
}
