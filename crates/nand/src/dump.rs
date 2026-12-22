// SPDX-License-Identifier: GPL-3.0-or-later
//! The raw dump container: dump bytes plus the geometry and page layout that describe
//! them, and a small text format for that metadata.
//!
//! # Provenance
//!
//! Our own design. The page/spare/chip ordering follows the ONFI and JEDEC page model
//! (see [`crate::layout`]). No existing dump file format was consulted; interop with
//! other tools' formats is left for when they are publicly documented.
//!
//! # Metadata text format
//!
//! One `key = value` per line; `#` starts a comment. Keys: `chips`, `dies_per_chip`,
//! `planes_per_die`, `blocks_per_plane`, `pages_per_block`, `page_size`, `spare_size`,
//! `ecc_m`, `ecc_t`, `ecc_bit_order` (`msb` or `lsb`), optional `ecc_prim_poly` (hex),
//! and one `chunk = DATA_OFF+LEN META_OFF+LEN PARITY_OFF+LEN` line per chunk, in order.

use crate::bch::{BchParams, BitOrder};
use crate::layout::{ChunkLayout, Geometry, PageLayout, PhysPage, Span};
use crate::{Error, Result};

/// A raw NAND dump with its description.
#[derive(Debug, Clone)]
pub struct Dump {
    geometry: Geometry,
    layout: PageLayout,
    bytes: Vec<u8>,
}

impl Dump {
    /// Wraps dump bytes (all chips concatenated in chip order). Checks that the layout
    /// matches the geometry's raw page size and that the length is exact.
    pub fn new(geometry: Geometry, layout: PageLayout, bytes: Vec<u8>) -> Result<Dump> {
        geometry.validate()?;
        layout.validate()?;
        if layout.raw_page_size != geometry.raw_page_size() {
            return Err(Error::InvalidLayout(format!(
                "layout is for {}-byte pages, geometry has {}",
                layout.raw_page_size,
                geometry.raw_page_size()
            )));
        }
        if bytes.len() != geometry.total_bytes() {
            return Err(Error::SizeMismatch {
                what: "dump",
                expected: geometry.total_bytes(),
                actual: bytes.len(),
            });
        }
        Ok(Dump {
            geometry,
            layout,
            bytes,
        })
    }

    /// Builds a dump from one image per chip (as read by a programmer, chip by chip).
    pub fn from_chip_images(
        geometry: Geometry,
        layout: PageLayout,
        chips: &[Vec<u8>],
    ) -> Result<Dump> {
        geometry.validate()?;
        if chips.len() != geometry.chips as usize {
            return Err(Error::InvalidGeometry(format!(
                "{} chip images for {} chips",
                chips.len(),
                geometry.chips
            )));
        }
        let per_chip = geometry.pages_per_chip() * geometry.raw_page_size();
        let mut bytes = Vec::with_capacity(geometry.total_bytes());
        for c in chips {
            if c.len() != per_chip {
                return Err(Error::SizeMismatch {
                    what: "chip image",
                    expected: per_chip,
                    actual: c.len(),
                });
            }
            bytes.extend_from_slice(c);
        }
        Dump::new(geometry, layout, bytes)
    }

    /// The geometry.
    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    /// The page layout.
    pub fn layout(&self) -> &PageLayout {
        &self.layout
    }

    /// All dump bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes the dump, returning its bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Number of pages.
    pub fn page_count(&self) -> usize {
        self.geometry.total_pages()
    }

    /// Raw page (main + spare) at dump index `idx`.
    pub fn page(&self, idx: usize) -> &[u8] {
        let r = self.geometry.raw_page_size();
        &self.bytes[idx * r..(idx + 1) * r]
    }

    /// Mutable raw page at dump index `idx`.
    pub fn page_mut(&mut self, idx: usize) -> &mut [u8] {
        let r = self.geometry.raw_page_size();
        &mut self.bytes[idx * r..(idx + 1) * r]
    }

    /// Raw page at a physical address.
    pub fn page_at(&self, p: PhysPage) -> &[u8] {
        self.page(self.geometry.page_index(p))
    }

    /// The metadata (geometry and layout) as text; see the module docs.
    pub fn metadata_text(&self) -> String {
        metadata_text(&self.geometry, &self.layout)
    }
}

/// Serialises a geometry and layout to the metadata text format.
pub fn metadata_text(g: &Geometry, l: &PageLayout) -> String {
    let mut s = String::from("# drivesalvage-nand dump metadata v1\n");
    for (k, v) in [
        ("chips", g.chips as usize),
        ("dies_per_chip", g.dies_per_chip as usize),
        ("planes_per_die", g.planes_per_die as usize),
        ("blocks_per_plane", g.blocks_per_plane as usize),
        ("pages_per_block", g.pages_per_block as usize),
        ("page_size", g.page_size),
        ("spare_size", g.spare_size),
        ("ecc_m", l.ecc.m as usize),
        ("ecc_t", l.ecc.t as usize),
    ] {
        s.push_str(&format!("{k} = {v}\n"));
    }
    let order = match l.ecc.bit_order {
        BitOrder::MsbFirst => "msb",
        BitOrder::LsbFirst => "lsb",
    };
    s.push_str(&format!("ecc_bit_order = {order}\n"));
    if let Some(p) = l.ecc.prim_poly {
        s.push_str(&format!("ecc_prim_poly = {p:#x}\n"));
    }
    for c in &l.chunks {
        s.push_str(&format!(
            "chunk = {}+{} {}+{} {}+{}\n",
            c.data.offset, c.data.len, c.meta.offset, c.meta.len, c.parity.offset, c.parity.len
        ));
    }
    s
}

fn parse_span(tok: &str) -> Result<Span> {
    let (o, l) = tok
        .split_once('+')
        .ok_or_else(|| Error::Metadata(format!("span {tok:?} is not OFFSET+LEN")))?;
    let num = |x: &str| {
        x.trim()
            .parse::<usize>()
            .map_err(|e| Error::Metadata(format!("{x:?}: {e}")))
    };
    Ok(Span::new(num(o)?, num(l)?))
}

/// Parses the metadata text format back into a geometry and a validated layout.
pub fn parse_metadata(text: &str) -> Result<(Geometry, PageLayout)> {
    let mut kv = std::collections::HashMap::new();
    let mut chunks = Vec::new();
    let mut prim_poly = None;
    let mut bit_order = BitOrder::MsbFirst;
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| Error::Metadata(format!("line {}: expected key = value", n + 1)))?;
        let (k, v) = (k.trim(), v.trim());
        match k {
            "chunk" => {
                let toks: Vec<&str> = v.split_whitespace().collect();
                if toks.len() != 3 {
                    return Err(Error::Metadata(format!(
                        "line {}: chunk needs three spans",
                        n + 1
                    )));
                }
                chunks.push(ChunkLayout {
                    data: parse_span(toks[0])?,
                    meta: parse_span(toks[1])?,
                    parity: parse_span(toks[2])?,
                });
            }
            "ecc_bit_order" => {
                bit_order = match v {
                    "msb" => BitOrder::MsbFirst,
                    "lsb" => BitOrder::LsbFirst,
                    _ => return Err(Error::Metadata(format!("bad bit order {v:?}"))),
                }
            }
            "ecc_prim_poly" => {
                let hex = v.trim_start_matches("0x");
                prim_poly = Some(
                    u32::from_str_radix(hex, 16)
                        .map_err(|e| Error::Metadata(format!("ecc_prim_poly: {e}")))?,
                );
            }
            _ => {
                let val: usize = v
                    .parse()
                    .map_err(|e| Error::Metadata(format!("{k}: {e}")))?;
                if kv.insert(k.to_string(), val).is_some() {
                    return Err(Error::Metadata(format!("duplicate key {k}")));
                }
            }
        }
    }
    let get = |k: &str| {
        kv.get(k)
            .copied()
            .ok_or_else(|| Error::Metadata(format!("missing key {k}")))
    };
    let get32 = |k: &str| {
        get(k).and_then(|v| u32::try_from(v).map_err(|_| Error::Metadata(format!("{k} too large"))))
    };
    let g = Geometry {
        chips: get32("chips")?,
        dies_per_chip: get32("dies_per_chip")?,
        planes_per_die: get32("planes_per_die")?,
        blocks_per_plane: get32("blocks_per_plane")?,
        pages_per_block: get32("pages_per_block")?,
        page_size: get("page_size")?,
        spare_size: get("spare_size")?,
    };
    g.validate()?;
    let ecc = BchParams {
        m: get32("ecc_m")?,
        t: get32("ecc_t")?,
        prim_poly,
        bit_order,
    };
    let layout = PageLayout::custom(g.raw_page_size(), chunks, ecc)?;
    Ok((g, layout))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom() -> Geometry {
        Geometry {
            chips: 2,
            dies_per_chip: 1,
            planes_per_die: 2,
            blocks_per_plane: 2,
            pages_per_block: 4,
            page_size: 2048,
            spare_size: 64,
        }
    }

    #[test]
    fn metadata_round_trip() {
        let g = geom();
        let ecc = BchParams {
            bit_order: BitOrder::LsbFirst,
            prim_poly: Some(0x201B),
            ..BchParams::new(13, 8)
        };
        let l = PageLayout::grouped(&g, 4, 512, 2, ecc).unwrap();
        let text = metadata_text(&g, &l);
        let (g2, l2) = parse_metadata(&text).unwrap();
        assert_eq!(g2, g);
        assert_eq!(l2, l);
        assert!(parse_metadata("chips = 1\n").is_err());
        assert!(parse_metadata(&text.replace("lsb", "middle")).is_err());
    }

    #[test]
    fn container_checks_sizes_and_slices_pages() {
        let g = geom();
        let l = PageLayout::interleaved(&g, 4, 512, 2, BchParams::new(13, 8)).unwrap();
        assert!(Dump::new(g, l.clone(), vec![0; 10]).is_err());
        let per_chip = g.pages_per_chip() * g.raw_page_size();
        let chips = vec![vec![0xAA; per_chip], vec![0x55; per_chip]];
        let d = Dump::from_chip_images(g, l.clone(), &chips).unwrap();
        assert_eq!(d.page_count(), 32);
        assert!(d.page(15).iter().all(|&b| b == 0xAA));
        assert!(d.page(16).iter().all(|&b| b == 0x55));
        let p = g.phys_page(16);
        assert_eq!(p.chip, 1);
        assert_eq!(d.page_at(p), d.page(16));
        assert!(Dump::from_chip_images(g, l, &chips[..1]).is_err());
    }
}
