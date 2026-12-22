// SPDX-License-Identifier: GPL-3.0-or-later
//! Reconstruction: raw dump in, linear logical image and a report out.
//!
//! # Provenance
//!
//! The pipeline order (split pages, correct with ECC, descramble, map pages through the
//! translation layer, emit an image) follows the procedure described by Breeuwsma et
//! al., "Forensic Data Recovery from Flash Memory" (SSDDFJ 2007). The FTL rebuild
//! (newest sequence number wins) follows the log-structured model of Gal & Toledo, ACM
//! Computing Surveys 37(2), 2005. Implementation and record format are our own; see
//! [`crate::ftl`].
//!
//! # Steps
//!
//! 1. **Pages.** Each raw page with at most `erased_max_zero_bits` zero bits is erased.
//!    Every other page is split into chunks per the [`PageLayout`] and each chunk is
//!    BCH-decoded. Uncorrectable chunks keep their raw bytes and are reported.
//! 2. **Descramble.** ECC protects scrambled data, so this runs after ECC: with a
//!    known [`Scrambler`], or with a key estimated from the ECC-clean pages (one key
//!    for the whole dump, or one per page-in-block position).
//! 3. **Map.** [`Mapping::SpareFtl`]: read each page's [`SpareRecord`]; for each logical
//!    page take the copy with the highest sequence number (older copies are stale).
//!    [`Mapping::Static`]: no FTL; logical page n is write n of the [`Interleave`],
//!    i.e. the interleave across chips, dies and planes is undone directly.
//! 4. **Image.** Logical pages in order; pages without any copy are filled with `fill`
//!    and listed as missing; pages whose chosen copy has an uncorrectable chunk are
//!    emitted with the uncorrected data and listed.

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::bch::Uncorrectable;
use crate::dump::Dump;
use crate::ftl::SpareRecord;
use crate::layout::{Interleave, PageLayout, PhysPage};
use crate::scramble::Scrambler;
use crate::xorkey::{estimate_static_key, EstimateOptions, KeyEstimate};
use crate::{Error, Result};

/// How to remove the scrambling.
#[derive(Debug, Clone, PartialEq)]
pub enum Descramble {
    /// The data is not scrambled.
    None,
    /// The scrambler is known.
    Known(Scrambler),
    /// Estimate one static key for all pages ([`crate::xorkey`]).
    EstimateStatic(EstimateOptions),
    /// Estimate one static key per page-in-block position (for keystreams seeded by
    /// the page number within the block).
    EstimatePageInBlock(EstimateOptions),
}

/// How logical pages map to physical pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    /// Spare-area FTL records; newest sequence number wins.
    SpareFtl,
    /// No FTL: logical page n is write n of the interleave.
    Static,
}

/// Reconstruction settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconstructConfig {
    /// Striping across chips, dies and planes (used by [`Mapping::Static`]).
    pub interleave: Interleave,
    /// Descrambling.
    pub descramble: Descramble,
    /// Logical-to-physical mapping.
    pub mapping: Mapping,
    /// Number of logical pages in the output; `None` = highest LPN below the physical
    /// page count, + 1 (SpareFtl), or every physical page (Static).
    pub logical_pages: Option<usize>,
    /// Byte used for missing pages.
    pub fill: u8,
    /// A page with at most this many zero bits counts as erased; `None` = t x chunks.
    pub erased_max_zero_bits: Option<usize>,
}

impl Default for ReconstructConfig {
    fn default() -> Self {
        ReconstructConfig {
            interleave: Interleave::default(),
            descramble: Descramble::None,
            mapping: Mapping::SpareFtl,
            logical_pages: None,
            fill: 0,
            erased_max_zero_bits: None,
        }
    }
}

/// A programmed page with at least one uncorrectable chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncorrectablePage {
    /// Dump index.
    pub page_index: usize,
    /// Physical address.
    pub phys: PhysPage,
    /// Indices of the uncorrectable chunks.
    pub chunks: Vec<usize>,
    /// The page's FTL record as read (possibly from uncorrected metadata).
    pub record: Option<SpareRecord>,
}

/// What the reconstruction found.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// Physical pages in the dump.
    pub total_pages: usize,
    /// Pages detected as erased.
    pub erased_pages: usize,
    /// Pages holding data.
    pub programmed_pages: usize,
    /// Chunks that decoded without errors.
    pub clean_chunks: usize,
    /// Chunks with corrected errors.
    pub corrected_chunks: usize,
    /// Bits corrected in total.
    pub corrected_bits: u64,
    /// Pages with uncorrectable chunks, in dump order.
    pub uncorrectable: Vec<UncorrectablePage>,
    /// Programmed pages without a usable FTL record or with an LPN out of range
    /// (SpareFtl only).
    pub unattributed_pages: Vec<usize>,
    /// Older copies superseded by a newer one (SpareFtl only).
    pub stale_copies: usize,
    /// Logical pages in the image.
    pub logical_pages: usize,
    /// Bytes per logical page.
    pub logical_page_size: usize,
    /// Logical pages with no copy, filled with the fill byte.
    pub missing: Vec<u32>,
    /// Logical pages whose chosen copy has an uncorrectable chunk.
    pub uncorrectable_logical: Vec<u32>,
    /// Key estimates made (one, or one per page-in-block position).
    pub key_estimates: Vec<KeyEstimate>,
}

impl Report {
    /// Dump indices of the uncorrectable pages.
    pub fn uncorrectable_page_indices(&self) -> Vec<usize> {
        self.uncorrectable.iter().map(|u| u.page_index).collect()
    }

    /// A short human-readable summary.
    pub fn summary(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "pages: {} total, {} erased, {} programmed",
            self.total_pages, self.erased_pages, self.programmed_pages
        );
        let _ = writeln!(
            s,
            "ecc: {} clean chunks, {} corrected chunks ({} bits), {} uncorrectable pages",
            self.clean_chunks,
            self.corrected_chunks,
            self.corrected_bits,
            self.uncorrectable.len()
        );
        for (i, k) in self.key_estimates.iter().enumerate() {
            let _ = writeln!(
                s,
                "key {i}: support {} of {} pages, agreement {:.4}, confidence {:.4}",
                k.cluster_support, k.pages_considered, k.mean_byte_agreement, k.confidence
            );
        }
        let _ = writeln!(
            s,
            "ftl: {} logical pages of {} bytes, {} stale copies, {} unattributed pages",
            self.logical_pages,
            self.logical_page_size,
            self.stale_copies,
            self.unattributed_pages.len()
        );
        let _ = writeln!(
            s,
            "image: {} missing pages, {} uncorrectable pages",
            self.missing.len(),
            self.uncorrectable_logical.len()
        );
        s
    }
}

/// A reconstructed image and its report.
#[derive(Debug, Clone)]
pub struct Reconstruction {
    /// The linear logical image.
    pub image: Vec<u8>,
    /// What was found.
    pub report: Report,
}

struct PageState {
    data: Vec<u8>,
    meta: Vec<u8>,
    bad_chunks: Vec<usize>,
}

fn is_erased(raw: &[u8], max_zero_bits: usize) -> bool {
    let mut zeros = 0usize;
    for &b in raw {
        zeros += b.count_zeros() as usize;
        if zeros > max_zero_bits {
            return false;
        }
    }
    true
}

struct EccCounts {
    clean: usize,
    corrected: usize,
    bits: u64,
}

fn decode_page(
    layout: &PageLayout,
    codes: &crate::layout::ChunkCodes,
    raw: &[u8],
    counts: &mut EccCounts,
) -> PageState {
    let mut data = Vec::with_capacity(layout.data_bytes());
    let mut meta = Vec::with_capacity(layout.meta_bytes());
    let mut bad_chunks = Vec::new();
    let mut msg = Vec::new();
    let mut parity = Vec::new();
    for (ci, c) in layout.chunks.iter().enumerate() {
        msg.clear();
        msg.extend_from_slice(&raw[c.data.range()]);
        msg.extend_from_slice(&raw[c.meta.range()]);
        parity.clear();
        parity.extend_from_slice(&raw[c.parity.range()]);
        match codes.for_chunk(ci).decode(&mut msg, &mut parity) {
            Ok(0) => counts.clean += 1,
            Ok(n) => {
                counts.corrected += 1;
                counts.bits += n as u64;
            }
            Err(Uncorrectable) => bad_chunks.push(ci),
        }
        data.extend_from_slice(&msg[..c.data.len]);
        meta.extend_from_slice(&msg[c.data.len..]);
    }
    PageState {
        data,
        meta,
        bad_chunks,
    }
}

fn estimate(
    states: &[Option<PageState>],
    members: impl Iterator<Item = usize>,
    opts: &EstimateOptions,
) -> Option<KeyEstimate> {
    let refs: Vec<&[u8]> = members
        .filter_map(|i| states[i].as_ref())
        .filter(|s| s.bad_chunks.is_empty())
        .map(|s| s.data.as_slice())
        .collect();
    if refs.is_empty() {
        return None;
    }
    estimate_static_key(&refs, opts)
}

/// Rebuilds the logical image from a dump.
pub fn reconstruct(dump: &Dump, cfg: &ReconstructConfig) -> Result<Reconstruction> {
    let g = *dump.geometry();
    let layout = dump.layout();
    let codes = layout.build_codes()?;
    let total = g.total_pages();
    let pb = layout.data_bytes();
    let erased_max = cfg
        .erased_max_zero_bits
        .unwrap_or(layout.ecc.t as usize * layout.chunks.len());

    // 1. Erased detection and ECC.
    let mut counts = EccCounts {
        clean: 0,
        corrected: 0,
        bits: 0,
    };
    let mut states: Vec<Option<PageState>> = Vec::with_capacity(total);
    for idx in 0..total {
        let raw = dump.page(idx);
        if is_erased(raw, erased_max) {
            states.push(None);
        } else {
            states.push(Some(decode_page(layout, &codes, raw, &mut counts)));
        }
    }
    let erased_pages = states.iter().filter(|s| s.is_none()).count();

    // 2. Descramble.
    let mut key_estimates = Vec::new();
    match &cfg.descramble {
        Descramble::None => {}
        Descramble::Known(s) => {
            for (idx, st) in states.iter_mut().enumerate() {
                if let Some(st) = st {
                    s.apply(&g, idx, &mut st.data);
                }
            }
        }
        Descramble::EstimateStatic(opts) => {
            let est = estimate(&states, 0..total, opts).ok_or_else(|| {
                Error::KeyEstimation("no ECC-clean programmed pages to estimate from".into())
            })?;
            let s = Scrambler::StaticKey(est.key.clone());
            for (idx, st) in states.iter_mut().enumerate() {
                if let Some(st) = st {
                    s.apply(&g, idx, &mut st.data);
                }
            }
            key_estimates.push(est);
        }
        Descramble::EstimatePageInBlock(opts) => {
            let ppb = g.pages_per_block as usize;
            for class in 0..ppb {
                let members = (class..total).step_by(ppb);
                if members.clone().all(|i| states[i].is_none()) {
                    continue;
                }
                let est = estimate(&states, members.clone(), opts).ok_or_else(|| {
                    Error::KeyEstimation(format!(
                        "no ECC-clean programmed pages at page {class} of a block"
                    ))
                })?;
                let s = Scrambler::StaticKey(est.key.clone());
                for idx in members {
                    if let Some(st) = states[idx].as_mut() {
                        s.apply(&g, idx, &mut st.data);
                    }
                }
                key_estimates.push(est);
            }
        }
    }

    // 3. Map logical pages to physical copies.
    let mut unattributed_pages = Vec::new();
    let mut stale_copies = 0;
    let (logical_pages, chosen): (usize, Vec<Option<usize>>) = match cfg.mapping {
        Mapping::SpareFtl => {
            let mut best: HashMap<u32, (u32, usize)> = HashMap::new();
            for (idx, st) in states.iter().enumerate() {
                let Some(st) = st else { continue };
                match SpareRecord::read(&st.meta) {
                    None => unattributed_pages.push(idx),
                    Some(r) => {
                        let e = best.entry(r.lpn).or_insert((r.seq, idx));
                        if e.1 != idx {
                            stale_copies += 1;
                            if r.seq > e.0 {
                                *e = (r.seq, idx);
                            }
                        }
                    }
                }
            }
            // Without an explicit size, the image ends at the highest plausible LPN: a
            // logical space larger than the physical page count is taken as garbage
            // metadata, and those pages are reported as unattributed.
            let n = cfg.logical_pages.unwrap_or_else(|| {
                best.keys()
                    .filter(|&&l| (l as usize) < total)
                    .max()
                    .map_or(0, |&m| m as usize + 1)
            });
            let mut chosen = vec![None; n];
            for (&lpn, &(_, idx)) in &best {
                match chosen.get_mut(lpn as usize) {
                    Some(slot) => *slot = Some(idx),
                    None => unattributed_pages.push(idx),
                }
            }
            unattributed_pages.sort_unstable();
            (n, chosen)
        }
        Mapping::Static => {
            let n = cfg.logical_pages.unwrap_or(total);
            let chosen = (0..n)
                .map(|w| {
                    cfg.interleave
                        .phys_of_write(&g, w)
                        .map(|p| g.page_index(p))
                        .filter(|&idx| states[idx].is_some())
                })
                .collect();
            (n, chosen)
        }
    };

    // 4. Image.
    let mut image = vec![cfg.fill; logical_pages * pb];
    let mut missing = Vec::new();
    let mut uncorrectable_logical = Vec::new();
    for (lpn, c) in chosen.iter().enumerate() {
        match c.and_then(|idx| states[idx].as_ref()) {
            None => missing.push(lpn as u32),
            Some(st) => {
                image[lpn * pb..(lpn + 1) * pb].copy_from_slice(&st.data);
                if !st.bad_chunks.is_empty() {
                    uncorrectable_logical.push(lpn as u32);
                }
            }
        }
    }
    let uncorrectable = states
        .iter()
        .enumerate()
        .filter_map(|(idx, st)| {
            let st = st.as_ref()?;
            (!st.bad_chunks.is_empty()).then(|| UncorrectablePage {
                page_index: idx,
                phys: g.phys_page(idx),
                chunks: st.bad_chunks.clone(),
                record: SpareRecord::read(&st.meta),
            })
        })
        .collect();

    Ok(Reconstruction {
        image,
        report: Report {
            total_pages: total,
            erased_pages,
            programmed_pages: total - erased_pages,
            clean_chunks: counts.clean,
            corrected_chunks: counts.corrected,
            corrected_bits: counts.bits,
            uncorrectable,
            unattributed_pages,
            stale_copies,
            logical_pages,
            logical_page_size: pb,
            missing,
            uncorrectable_logical,
            key_estimates,
        },
    })
}
