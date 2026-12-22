// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic synthetic raw-dump generator: logical image in, raw NAND dump out,
//! with the ground truth needed to check a reconstruction.
//!
//! # Provenance
//!
//! Our own model, built from public concepts only: ONFI/JEDEC page, spare, block,
//! plane and die organisation; per-sector BCH parity (Lin & Costello, chapter 6);
//! XOR scrambling and spare-area FTL records as described by Breeuwsma et al.,
//! "Forensic Data Recovery from Flash Memory" (SSDDFJ 2007); a log-structured FTL that
//! appends every write and leaves stale copies behind (Gal & Toledo, ACM Computing
//! Surveys 37(2), 2005). It imitates no particular controller. No real dump was used.
//!
//! # Model
//!
//! - The logical image is split into logical pages of `layout.data_bytes()` bytes.
//! - Writes: every logical page once in order, then `rewrites` randomly chosen logical
//!   pages again. Write `w` gets sequence number `first_seq + w` and lands at
//!   [`Interleave::phys_of_write`]`(w)`, striped across chips, dies and planes.
//! - The last write of each logical page carries the image content; earlier (stale)
//!   copies carry random "old" content, so picking the wrong copy is detectable.
//! - Each written page: user data scrambled per [`Scrambler`], an FTL
//!   [`SpareRecord`] at the start of the metadata (rest 0xFF), BCH parity per chunk over
//!   data + metadata. Unwritten pages and unused bytes stay 0xFF (erased).
//! - Bit errors: some programmed pages get one chunk with `t + 1 + beyond_extra` flips
//!   inside that chunk's data bytes (beyond correction; kept out of the metadata so the
//!   page stays attributable). Independently, each other chunk of a programmed page gets
//!   1..=max flips anywhere in its codeword bits with probability
//!   `correctable_chunk_rate`.

use std::collections::HashMap;

use crate::dump::Dump;
use crate::ftl::{SpareRecord, NO_LPN, RECORD_LEN};
use crate::layout::{ChunkCodes, ChunkLayout, Geometry, Interleave, PageLayout};
use crate::prng::SplitMix64;
use crate::scramble::Scrambler;
use crate::{Error, Result};

/// Bit-error injection settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ErrorModel {
    /// Probability that a programmed chunk gets correctable errors.
    pub correctable_chunk_rate: f64,
    /// Most flips per correctable chunk, clamped to t; 0 means t.
    pub max_correctable: usize,
    /// Number of programmed pages that get one uncorrectable chunk.
    pub uncorrectable_pages: usize,
    /// Flips beyond t + 1 in an uncorrectable chunk.
    pub beyond_extra: usize,
}

impl ErrorModel {
    /// No bit errors.
    pub fn none() -> ErrorModel {
        ErrorModel {
            correctable_chunk_rate: 0.0,
            max_correctable: 0,
            uncorrectable_pages: 0,
            beyond_extra: 0,
        }
    }
}

/// Generator settings.
#[derive(Debug, Clone)]
pub struct SynthConfig {
    /// Chip organisation.
    pub geometry: Geometry,
    /// Page layout and ECC.
    pub layout: PageLayout,
    /// Write striping.
    pub interleave: Interleave,
    /// Data scrambling.
    pub scrambler: Scrambler,
    /// Extra writes of random logical pages after the first full pass.
    pub rewrites: usize,
    /// Sequence number of the first write.
    pub first_seq: u32,
    /// PRNG seed for everything random.
    pub seed: u64,
    /// Bit errors to inject.
    pub errors: ErrorModel,
}

/// One write of the simulated FTL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteRecord {
    /// Logical page written.
    pub lpn: u32,
    /// Its sequence number.
    pub seq: u32,
    /// Dump index of the physical page it went to.
    pub page_index: usize,
    /// Whether this is the newest copy of the logical page.
    pub current: bool,
}

/// What the generator did: the ground truth for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truth {
    /// Logical pages in the image.
    pub logical_pages: usize,
    /// Every write, in order.
    pub writes: Vec<WriteRecord>,
    /// For each logical page, the dump index of its current copy.
    pub current_page: Vec<usize>,
    /// Bits flipped within correction capability.
    pub correctable_bits: u64,
    /// Chunks that received correctable flips.
    pub correctable_chunks: usize,
    /// Dump indices of pages with an uncorrectable chunk, sorted.
    pub uncorrectable_pages: Vec<usize>,
    /// Logical pages whose current copy is uncorrectable, sorted.
    pub uncorrectable_lpns: Vec<u32>,
}

/// A generated dump and its ground truth.
#[derive(Debug, Clone)]
pub struct SynthDump {
    /// The raw dump.
    pub dump: Dump,
    /// What went into it.
    pub truth: Truth,
}

/// Writes one page's chunks (data, metadata, parity) into a raw page buffer.
pub fn assemble_page(
    layout: &PageLayout,
    codes: &ChunkCodes,
    data: &[u8],
    meta: &[u8],
    page: &mut [u8],
) {
    let (mut d, mut m) = (0, 0);
    let mut msg = Vec::new();
    for (i, c) in layout.chunks.iter().enumerate() {
        msg.clear();
        msg.extend_from_slice(&data[d..d + c.data.len]);
        msg.extend_from_slice(&meta[m..m + c.meta.len]);
        page[c.data.range()].copy_from_slice(&msg[..c.data.len]);
        page[c.meta.range()].copy_from_slice(&msg[c.data.len..]);
        codes
            .for_chunk(i)
            .encode_into(&msg, &mut page[c.parity.range()]);
        d += c.data.len;
        m += c.meta.len;
    }
}

fn flip_codeword_bit(page: &mut [u8], c: &ChunkLayout, layout: &PageLayout, pos: usize) {
    let dbits = 8 * c.data.len;
    let mbits = 8 * c.meta.len;
    if pos < dbits {
        page[c.data.offset + pos / 8] ^= 1 << (pos % 8);
    } else if pos < dbits + mbits {
        let p = pos - dbits;
        page[c.meta.offset + p / 8] ^= 1 << (p % 8);
    } else {
        let q = pos - dbits - mbits;
        page[c.parity.offset + q / 8] ^= layout.bit_order().mask(q);
    }
}

/// Generates a raw dump from a logical image. The image length must be a non-zero
/// multiple of `layout.data_bytes()`.
pub fn generate(logical: &[u8], cfg: &SynthConfig) -> Result<SynthDump> {
    let g = cfg.geometry;
    let layout = &cfg.layout;
    g.validate()?;
    layout.validate()?;
    if layout.raw_page_size != g.raw_page_size() {
        return Err(Error::InvalidLayout(
            "layout does not match the geometry".into(),
        ));
    }
    let pb = layout.data_bytes();
    if logical.is_empty() || !logical.len().is_multiple_of(pb) {
        return Err(Error::Capacity(format!(
            "logical image of {} bytes is not a non-zero multiple of the {pb}-byte page",
            logical.len()
        )));
    }
    if layout.meta_bytes() < RECORD_LEN {
        return Err(Error::InvalidLayout(format!(
            "the FTL record needs {RECORD_LEN} metadata bytes per page, layout has {}",
            layout.meta_bytes()
        )));
    }
    let lp = logical.len() / pb;
    let n_writes = lp + cfg.rewrites;
    if n_writes > g.total_pages() || lp >= NO_LPN as usize {
        return Err(Error::Capacity(format!(
            "{n_writes} writes do not fit {} physical pages",
            g.total_pages()
        )));
    }
    if u64::from(cfg.first_seq) + n_writes as u64 > u64::from(u32::MAX) {
        return Err(Error::Capacity("sequence numbers overflow".into()));
    }
    let codes = layout.build_codes()?;
    let mut rng = SplitMix64::new(cfg.seed);

    let mut lpns: Vec<u32> = (0..lp as u32).collect();
    for _ in 0..cfg.rewrites {
        lpns.push(rng.index(lp) as u32);
    }
    let mut last = vec![0usize; lp];
    for (w, &l) in lpns.iter().enumerate() {
        last[l as usize] = w;
    }

    let raw = g.raw_page_size();
    let mut bytes = vec![0xFFu8; g.total_bytes()];
    let mut writes = Vec::with_capacity(n_writes);
    let mut data = vec![0u8; pb];
    let mut meta = vec![0xFFu8; layout.meta_bytes()];
    for (w, &lpn) in lpns.iter().enumerate() {
        let phys = cfg
            .interleave
            .phys_of_write(&g, w)
            .expect("capacity checked above");
        let idx = g.page_index(phys);
        let current = last[lpn as usize] == w;
        if current {
            let l = lpn as usize;
            data.copy_from_slice(&logical[l * pb..(l + 1) * pb]);
        } else {
            rng.fill_bytes(&mut data);
        }
        cfg.scrambler.apply(&g, idx, &mut data);
        meta.fill(0xFF);
        let seq = cfg.first_seq + w as u32;
        SpareRecord { lpn, seq }.write(&mut meta);
        assemble_page(
            layout,
            &codes,
            &data,
            &meta,
            &mut bytes[idx * raw..(idx + 1) * raw],
        );
        writes.push(WriteRecord {
            lpn,
            seq,
            page_index: idx,
            current,
        });
    }

    // Uncorrectable chunks first, so correctable flips never land in the same chunk.
    let t = layout.ecc.t as usize;
    let e = cfg.errors;
    if e.uncorrectable_pages > writes.len() {
        return Err(Error::Capacity(format!(
            "{} uncorrectable pages requested, {} programmed",
            e.uncorrectable_pages,
            writes.len()
        )));
    }
    let mut bad_chunk: HashMap<usize, usize> = HashMap::new();
    for wi in rng.distinct(writes.len(), e.uncorrectable_pages) {
        let idx = writes[wi].page_index;
        let ci = rng.index(layout.chunks.len());
        let c = layout.chunks[ci];
        let flips = t + 1 + e.beyond_extra;
        if flips > 8 * c.data.len {
            return Err(Error::Capacity(format!(
                "{flips} flips do not fit chunk {ci}"
            )));
        }
        let page = &mut bytes[idx * raw..(idx + 1) * raw];
        for pos in rng.distinct(8 * c.data.len, flips) {
            page[c.data.offset + pos / 8] ^= 1 << (pos % 8);
        }
        bad_chunk.insert(idx, ci);
    }
    let maxc = if e.max_correctable == 0 {
        t
    } else {
        e.max_correctable.min(t)
    };
    let mut correctable_bits = 0u64;
    let mut correctable_chunks = 0usize;
    if e.correctable_chunk_rate > 0.0 {
        for w in &writes {
            let page = &mut bytes[w.page_index * raw..(w.page_index + 1) * raw];
            for (ci, c) in layout.chunks.iter().enumerate() {
                if bad_chunk.get(&w.page_index) == Some(&ci)
                    || rng.unit_f64() >= e.correctable_chunk_rate
                {
                    continue;
                }
                let k = 1 + rng.index(maxc);
                let nbits = 8 * (c.data.len + c.meta.len) + codes.for_chunk(ci).parity_bits();
                for pos in rng.distinct(nbits, k) {
                    flip_codeword_bit(page, c, layout, pos);
                }
                correctable_bits += k as u64;
                correctable_chunks += 1;
            }
        }
    }

    let mut uncorrectable_pages: Vec<usize> = bad_chunk.keys().copied().collect();
    uncorrectable_pages.sort_unstable();
    let mut uncorrectable_lpns: Vec<u32> = writes
        .iter()
        .filter(|w| w.current && bad_chunk.contains_key(&w.page_index))
        .map(|w| w.lpn)
        .collect();
    uncorrectable_lpns.sort_unstable();
    let current_page = last.iter().map(|&w| writes[w].page_index).collect();
    let dump = Dump::new(g, layout.clone(), bytes)?;
    Ok(SynthDump {
        dump,
        truth: Truth {
            logical_pages: lp,
            writes,
            current_page,
            correctable_bits,
            correctable_chunks,
            uncorrectable_pages,
            uncorrectable_lpns,
        },
    })
}

/// A deterministic logical image of `pages` pages of `page_bytes` bytes: a
/// `zero_fraction` share of zero-filled pages (as file systems have), the rest random,
/// text-like, or half-filled sectors.
pub fn logical_image(pages: usize, page_bytes: usize, zero_fraction: f64, seed: u64) -> Vec<u8> {
    const WORDS: [&[u8]; 8] = [
        b"flash ", b"page ", b"block ", b"spare ", b"sector ", b"the ", b"data ", b"\n",
    ];
    let mut rng = SplitMix64::new(seed);
    let mut out = vec![0u8; pages * page_bytes];
    for page in out.chunks_mut(page_bytes) {
        if rng.unit_f64() < zero_fraction {
            continue;
        }
        match rng.index(3) {
            0 => rng.fill_bytes(page),
            1 => {
                let mut pos = 0;
                while pos < page.len() {
                    let w = WORDS[rng.index(WORDS.len())];
                    let n = w.len().min(page.len() - pos);
                    page[pos..pos + n].copy_from_slice(&w[..n]);
                    pos += n;
                }
            }
            _ => {
                let half = page.len() / 2;
                rng.fill_bytes(&mut page[..half]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bch::BchParams;
    use crate::layout::{PhysPage, UnitOrder};

    fn small() -> SynthConfig {
        let g = Geometry {
            chips: 2,
            dies_per_chip: 1,
            planes_per_die: 2,
            blocks_per_plane: 4,
            pages_per_block: 8,
            page_size: 1024,
            spare_size: 64,
        };
        SynthConfig {
            geometry: g,
            layout: PageLayout::interleaved(&g, 2, 512, 4, BchParams::new(13, 8)).unwrap(),
            interleave: Interleave {
                order: UnitOrder::ChipFirst,
            },
            scrambler: Scrambler::None,
            rewrites: 10,
            first_seq: 100,
            seed: 5,
            errors: ErrorModel::none(),
        }
    }

    #[test]
    fn writes_stripe_and_erased_pages_stay_ff() {
        let cfg = small();
        let img = logical_image(40, 1024, 0.3, 1);
        let s = generate(&img, &cfg).unwrap();
        let g = cfg.geometry;
        assert_eq!(s.truth.writes.len(), 50);
        // First four writes hit chip 0 plane 0, chip 1 plane 0, chip 0 plane 1, chip 1 plane 1.
        let first: Vec<PhysPage> = s.truth.writes[..4]
            .iter()
            .map(|w| g.phys_page(w.page_index))
            .collect();
        assert_eq!(
            first.iter().map(|p| (p.chip, p.plane)).collect::<Vec<_>>(),
            [(0, 0), (1, 0), (0, 1), (1, 1)]
        );
        let used: std::collections::HashSet<usize> =
            s.truth.writes.iter().map(|w| w.page_index).collect();
        for idx in 0..g.total_pages() {
            let erased = s.dump.page(idx).iter().all(|&b| b == 0xFF);
            assert_eq!(erased, !used.contains(&idx), "page {idx}");
        }
        // The current copy of every logical page holds its content (no scrambler).
        for (lpn, &idx) in s.truth.current_page.iter().enumerate() {
            let page = s.dump.page(idx);
            let c = &cfg.layout.chunks;
            let mut data = page[c[0].data.range()].to_vec();
            data.extend_from_slice(&page[c[1].data.range()]);
            assert_eq!(data, &img[lpn * 1024..(lpn + 1) * 1024]);
        }
    }

    #[test]
    fn deterministic_and_counts_errors() {
        let mut cfg = small();
        cfg.errors = ErrorModel {
            correctable_chunk_rate: 0.5,
            max_correctable: 0,
            uncorrectable_pages: 3,
            beyond_extra: 2,
        };
        let img = logical_image(40, 1024, 0.3, 2);
        let a = generate(&img, &cfg).unwrap();
        let b = generate(&img, &cfg).unwrap();
        assert_eq!(a.dump.bytes(), b.dump.bytes());
        assert_eq!(a.truth, b.truth);
        assert_eq!(a.truth.uncorrectable_pages.len(), 3);
        assert!(a.truth.correctable_chunks > 20);
    }

    #[test]
    fn rejects_bad_inputs() {
        let cfg = small();
        assert!(generate(&[0u8; 1000], &cfg).is_err());
        assert!(generate(&[], &cfg).is_err());
        // 128 pages exist; 120 logical + 10 rewrites do not fit.
        assert!(generate(&vec![0u8; 120 * 1024], &cfg).is_err());
    }
}
