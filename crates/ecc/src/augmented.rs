// SPDX-License-Identifier: GPL-3.0-or-later
//! Finding the ECC area of an augmented image (an image read back from a disc
//! that was burned from `ecc augment` output).
//!
//! The first header copy sits right after the protected data, normally at the
//! sector named by the ISO 9660 primary volume descriptor's volume space size
//! (ECMA-119 8.4.8, sector 16, bytes 80-83 little-endian); the second at the last
//! sector of the area. Search order: the PVD's size, the last sector of the file
//! (and a few before it, for drives that pad), then, if asked, every sector.
//!
//! Provenance: original code; ECMA-119 for the PVD fields.

use std::fs::File;

use crate::format::{Header, Kind, HEADER_LEN, MAGIC};
use crate::io::read_full_at;

/// An ECC area found in an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The decoded header.
    pub header: Header,
    /// File offset of the area's block 0.
    pub area_off: u64,
    /// Which copy was read: 0 first, 1 last.
    pub copy: u8,
}

fn header_at(f: &File, block: u64) -> Option<Header> {
    let mut b = [0u8; HEADER_LEN];
    let n = read_full_at(f, &mut b, block * 2048).ok()?;
    if n < HEADER_LEN || &b[..8] != MAGIC {
        return None;
    }
    Header::decode(&b)
        .ok()
        .filter(|h| h.kind == Kind::Augmented)
}

fn accept(h: Header, block: u64, len: u64) -> Option<Found> {
    let lay = h.params.layout();
    let (area, copy) = if block == h.area_start {
        (block, 0)
    } else if block.checked_sub(lay.last_header) == Some(h.area_start) {
        (h.area_start, 1)
    } else {
        return None;
    };
    let _ = len;
    Some(Found {
        header: h,
        area_off: area * 2048,
        copy,
    })
}

/// ISO 9660 volume space size, if the PVD is readable.
pub fn iso_volume_blocks(f: &File) -> Option<u64> {
    let mut pvd = [0u8; 2048];
    let n = read_full_at(f, &mut pvd, 16 * 2048).ok()?;
    if n < 2048 || pvd[0] != 1 || &pvd[1..6] != b"CD001" {
        return None;
    }
    Some(u64::from(u32::from_le_bytes([
        pvd[80], pvd[81], pvd[82], pvd[83],
    ])))
}

/// Quick detection: PVD size and the end of the file.
pub fn detect_in(f: &File, len: u64) -> Option<Found> {
    let blocks = len / 2048;
    let mut cands = Vec::new();
    if let Some(n) = iso_volume_blocks(f) {
        cands.extend([n, n + 150]);
    }
    for back in 1..=16u64 {
        if let Some(b) = blocks.checked_sub(back) {
            cands.push(b);
        }
    }
    for b in cands {
        if b < blocks {
            if let Some(found) = header_at(f, b).and_then(|h| accept(h, b, len)) {
                return Some(found);
            }
        }
    }
    None
}

/// Thorough detection: [`detect_in`], then every 2048-byte block of the file.
pub fn scan(f: &File, len: u64) -> Option<Found> {
    if let Some(x) = detect_in(f, len) {
        return Some(x);
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < len {
        let n = read_full_at(f, &mut buf, off).ok()?;
        if n == 0 {
            break;
        }
        for at in (0..n).step_by(2048) {
            if n - at >= 8 && &buf[at..at + 8] == MAGIC {
                let blk = (off + at as u64) / 2048;
                if let Some(found) = header_at(f, blk).and_then(|h| accept(h, blk, len)) {
                    return Some(found);
                }
            }
        }
        off += n as u64;
    }
    None
}
