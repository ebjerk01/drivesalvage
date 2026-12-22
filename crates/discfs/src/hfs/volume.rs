// SPDX-License-Identifier: GPL-3.0-or-later
//! HFS Master Directory Block and HFS Plus volume header: finding a readable
//! copy, and the HFS wrapper around an embedded HFS Plus volume.
//!
//! Provenance: original code, written from Apple Technical Note TN1150 "HFS
//! Plus Volume Format" (2004): "Volume Header", "Fork Data Structure", "HFS
//! Wrapper"; and Inside Macintosh: Files (Apple, 1992), chapter 2 "File
//! Manager", "Data Organization on Volumes": the master directory block
//! (`drSigWord` .. `drCTExtRec`), its alternate copy in the next-to-last
//! logical block, and extent descriptors. No implementation source code was read.

use std::io::{Read, Seek};

use super::{be16, be64, macroman, AREA};
use crate::bytes::{be32, slice};
use crate::image::{DiscImage, ReadError, SECTOR};
use crate::report::{Issue, Severity};

/// HFS (Inside Macintosh: Files) or HFS Plus (TN1150).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fmt {
    /// HFS: 512-byte B-tree nodes, Mac OS Roman names, 16-bit block numbers.
    Hfs,
    /// HFS Plus / HFSX.
    Plus,
}

/// A fork as the volume header or a catalog record gives it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkData {
    /// Logical size in bytes.
    pub logical: u64,
    /// The first extents `(start block, block count)` (3 for HFS, 8 for HFS+).
    pub extents: Vec<(u32, u32)>,
}

/// HFS Plus fork data (TN1150 `HFSPlusForkData`, 80 bytes) at `off`.
pub fn fork_plus(b: &[u8], off: usize) -> Option<ForkData> {
    let logical = be64(b, off)?;
    let mut extents = Vec::with_capacity(8);
    for i in 0..8 {
        let o = off + 16 + 8 * i;
        extents.push((be32(b, o)?, be32(b, o + 4)?));
    }
    Some(ForkData { logical, extents })
}

/// HFS extent record (three `ExtDescriptor`s of 16-bit start and count) at `off`.
pub fn extents_hfs(b: &[u8], off: usize) -> Option<Vec<(u32, u32)>> {
    let mut v = Vec::with_capacity(3);
    for i in 0..3 {
        let o = off + 4 * i;
        v.push((u32::from(be16(b, o)?), u32::from(be16(b, o + 2)?)));
    }
    Some(v)
}

/// The volume as one header copy describes it.
#[derive(Debug, Clone)]
pub struct Vol {
    /// Format.
    pub fmt: Fmt,
    /// HFSX (signature 'HX'): names compare case-sensitively.
    pub hfsx: bool,
    /// Disc byte position of the volume (byte 0 of its boot blocks).
    pub vol_off: u64,
    /// Bytes of the volume.
    pub vol_len: u64,
    /// Disc byte position of allocation block 0.
    pub alloc_base: u64,
    /// Allocation block size.
    pub block_size: u64,
    /// Allocation blocks.
    pub total_blocks: u64,
    /// Free allocation blocks.
    pub free_blocks: u64,
    /// Files on the volume (HFS+: all; HFS: `drFilCnt`).
    pub file_count: u64,
    /// Folders on the volume.
    pub folder_count: u64,
    /// Volume name (HFS: `drVN`; HFS+ keeps it in the catalog).
    pub name: Option<String>,
    /// Creation date (Mac epoch seconds, local time).
    pub created: u32,
    /// Modification date (HFS: local time; HFS+: UTC).
    pub modified: u32,
    /// Volume attributes.
    pub attributes: u32,
    /// The extents overflow file.
    pub extents_file: ForkData,
    /// The catalog file.
    pub catalog_file: ForkData,
    /// Disc byte position of the header copy used.
    pub header_pos: u64,
    /// The alternate copy was used.
    pub alternate: bool,
    /// HFS only: the embedded HFS+ volume (`drEmbedSigWord`, start block,
    /// block count), when there is one.
    pub embedded: Option<(u16, u32, u32)>,
}

impl Vol {
    /// Whether HFS+ says the volume is journaled (TN1150
    /// `kHFSVolumeJournaledBit`, bit 13).
    pub fn journaled(&self) -> bool {
        self.fmt == Fmt::Plus && self.attributes & (1 << 13) != 0
    }

    /// Disc byte position of allocation block `b`.
    pub fn block_pos(&self, b: u64) -> u64 {
        self.alloc_base
            .saturating_add(b.saturating_mul(self.block_size))
    }
}

/// Parse an HFS+ / HFSX volume header (512 bytes) of a volume at `vol_off`.
pub fn parse_plus(b: &[u8], vol_off: u64, pos: u64) -> Option<Vol> {
    let sig = be16(b, 0)?;
    let hfsx = match sig {
        0x482B => false,
        0x4858 => true,
        _ => return None,
    };
    let version = be16(b, 2)?;
    if !(4..=5).contains(&version) {
        return None;
    }
    let bs = be32(b, 40)?;
    if !bs.is_power_of_two() || !(512..=(1 << 20)).contains(&bs) {
        return None;
    }
    let total = u64::from(be32(b, 44)?);
    if total == 0 {
        return None;
    }
    let bs = u64::from(bs);
    Some(Vol {
        fmt: Fmt::Plus,
        hfsx,
        vol_off,
        vol_len: total * bs,
        alloc_base: vol_off,
        block_size: bs,
        total_blocks: total,
        free_blocks: u64::from(be32(b, 48)?),
        file_count: u64::from(be32(b, 32)?),
        folder_count: u64::from(be32(b, 36)?),
        name: None,
        created: be32(b, 16)?,
        modified: be32(b, 20)?,
        attributes: be32(b, 4)?,
        extents_file: fork_plus(b, 192)?,
        catalog_file: fork_plus(b, 272)?,
        header_pos: pos,
        alternate: false,
        embedded: None,
    })
}

/// Parse an HFS master directory block (512 bytes) of a volume at `vol_off`.
pub fn parse_hfs(b: &[u8], vol_off: u64, pos: u64) -> Option<Vol> {
    if be16(b, 0)? != 0x4244 {
        return None;
    }
    let nblocks = u64::from(be16(b, 18)?);
    let bs = u64::from(be32(b, 20)?);
    if nblocks == 0 || bs == 0 || bs % 512 != 0 || bs > (1 << 24) {
        return None;
    }
    let al_st = u64::from(be16(b, 28)?);
    let name_len = usize::from(*b.get(36)?).min(27);
    let name = macroman::decode(slice(b, 37, name_len)?);
    let embed_sig = be16(b, 124)?;
    let embedded = matches!(embed_sig, 0x482B | 0x4858)
        .then(|| {
            Some((
                embed_sig,
                u32::from(be16(b, 126)?),
                u32::from(be16(b, 128)?),
            ))
        })
        .flatten();
    let fork = |size_off: usize, ext_off: usize| -> Option<ForkData> {
        Some(ForkData {
            logical: u64::from(be32(b, size_off)?),
            extents: extents_hfs(b, ext_off)?,
        })
    };
    Some(Vol {
        fmt: Fmt::Hfs,
        hfsx: false,
        vol_off,
        // Boot blocks, MDB, bitmap up to drAlBlSt, the allocation blocks and
        // the two trailing 512-byte blocks (alternate MDB and a spare).
        vol_len: al_st * 512 + nblocks * bs + 1024,
        alloc_base: vol_off + al_st * 512,
        block_size: bs,
        total_blocks: nblocks,
        free_blocks: u64::from(be16(b, 34)?),
        file_count: u64::from(be32(b, 84)?),
        folder_count: u64::from(be32(b, 88)?),
        name: Some(name),
        created: be32(b, 2)?,
        modified: be32(b, 6)?,
        attributes: u32::from(be16(b, 10)?),
        extents_file: fork(130, 134)?,
        catalog_file: fork(146, 150)?,
        header_pos: pos,
        alternate: false,
        embedded,
    })
}

/// Either header kind at `pos` for a volume starting at `vol_off`.
fn parse_any(b: &[u8], vol_off: u64, pos: u64) -> Option<Vol> {
    parse_plus(b, vol_off, pos).or_else(|| parse_hfs(b, vol_off, pos))
}

/// Whether the 512 bytes at 1024 of a volume look like an HFS / HFS+ header.
pub fn signature(b: &[u8]) -> bool {
    parse_any(b, 0, 1024).is_some()
}

/// What [`open`] found.
#[derive(Debug, Clone)]
pub struct Opened {
    /// The volume to read (the embedded HFS+ one for a wrapper).
    pub vol: Vol,
    /// The HFS wrapper, when the volume is embedded in one.
    pub wrapper: Option<Vol>,
}

/// The header of the volume at `off` (`len` bytes when known, else up to the
/// end of the image): the primary copy at `off + 1024`, else the alternate one
/// 1024 bytes before the end of the volume. Unwraps an HFS wrapper.
pub fn open<R: Read + Seek>(
    img: &mut DiscImage<R>,
    off: u64,
    len: Option<u64>,
    issues: &mut Vec<Issue>,
) -> Option<Opened> {
    let vol = header(img, off, len, "volume", issues)?;
    let Some((_, start, count)) = vol.embedded else {
        return Some(Opened { vol, wrapper: None });
    };
    let eoff = vol.block_pos(u64::from(start));
    let elen = u64::from(count) * vol.block_size;
    match header(img, eoff, Some(elen), "embedded HFS+ volume", issues) {
        Some(e) if e.fmt == Fmt::Plus => Some(Opened {
            vol: e,
            wrapper: Some(vol),
        }),
        _ => {
            issues.push(Issue::new(
                Severity::Error,
                AREA,
                Some(eoff / SECTOR),
                "HFS wrapper announces an embedded HFS+ volume, but no readable HFS+ volume \
                 header was found there; only the wrapper is listed",
            ));
            Some(Opened {
                vol: Vol {
                    embedded: None,
                    ..vol
                },
                wrapper: None,
            })
        }
    }
}

fn header<R: Read + Seek>(
    img: &mut DiscImage<R>,
    off: u64,
    len: Option<u64>,
    what: &str,
    issues: &mut Vec<Issue>,
) -> Option<Vol> {
    let pos = off.checked_add(1024)?;
    let why = match img.read_meta(pos, 512) {
        Ok(b) => match parse_any(&b, off, pos) {
            Some(v) => return Some(v),
            None => "holds no valid HFS / HFS+ signature".to_string(),
        },
        Err(e) => e.to_string(),
    };
    let bad_primary = |issues: &mut Vec<Issue>, used: Option<u64>| {
        issues.push(Issue::new(
            Severity::Error,
            AREA,
            Some(pos / SECTOR),
            match used {
                Some(p) => format!(
                    "{what} header (byte {pos}) {why}; the alternate copy at byte {p} is used"
                ),
                None => format!("{what} header (byte {pos}) {why}; no readable alternate copy"),
            },
        ));
    };
    // Alternate copy: 1024 bytes before the end of the volume. The volume
    // may be shorter than its partition (or the image padded past it), so
    // the last MiB is searched for a copy that agrees with its position.
    let end = len
        .and_then(|l| off.checked_add(l))
        .unwrap_or(u64::MAX)
        .min(img.size());
    let from = end.saturating_sub(1 << 20).max(off + 2048);
    let mut p = end.saturating_sub(1024) / 512 * 512;
    while p >= from {
        if let Ok(b) = img.read_meta(p, 512) {
            if let Some(v) = parse_any(&b, off, p) {
                if consistent(&v, off, p) {
                    bad_primary(issues, Some(p));
                    return Some(Vol {
                        alternate: true,
                        ..v
                    });
                }
            }
        }
        p -= 512;
    }
    bad_primary(issues, None);
    None
}

/// Whether an alternate header found at `p` belongs to a volume at `off`.
fn consistent(v: &Vol, off: u64, p: u64) -> bool {
    match v.fmt {
        Fmt::Plus => off + v.vol_len == p + 1024,
        // The HFS alternate MDB sits after the allocation blocks, in the
        // next-to-last 512-byte block of the volume (whose exact size the MDB
        // does not record).
        Fmt::Hfs => {
            p >= v.alloc_base + v.total_blocks * v.block_size
                && p < v.alloc_base + (v.total_blocks + 1) * v.block_size + 1024
        }
    }
}

/// Whether the sector at 16 starts an ISO 9660 volume descriptor (a hybrid disc).
pub fn iso_present<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    img.read_meta(16 * SECTOR, 8)
        .is_ok_and(|b| b.get(1..6) == Some(b"CD001"))
}

/// Whether a read failed because of unrescued bytes.
pub fn is_bad<T>(r: &Result<T, ReadError>) -> bool {
    matches!(r, Err(ReadError::Bad(_)))
}
