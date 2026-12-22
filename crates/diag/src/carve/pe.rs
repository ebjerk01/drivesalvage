// SPDX-License-Identifier: GPL-3.0-or-later
//! PE/COFF from the Microsoft PE Format specification: the MS-DOS stub's
//! e_lfanew (offset 3Ch), the "PE\0\0" signature, the COFF file header, the
//! optional header's data directories (the Certificate Table, entry 4, holds a
//! *file* offset) and the section table. The overlay is the data after the
//! last section's raw data, minus an Authenticode certificate table at the
//! end.
//!
//! Provenance: original code from the public specification.

use super::{le16, le32};

pub(crate) fn looks_like(d: &[u8]) -> bool {
    header(d).is_some()
}

fn header(d: &[u8]) -> Option<usize> {
    if !d.starts_with(b"MZ") {
        return None;
    }
    let pe = usize::try_from(le32(d, 0x3c)?).ok()?;
    (pe < 0x10_0000 && d.get(pe..pe + 4)? == b"PE\0\0").then_some(pe)
}

/// The overlay as (start, end), `None` when there is none.
pub(crate) fn overlay(d: &[u8]) -> Result<Option<(usize, usize)>, String> {
    let pe = header(d).ok_or("not a PE file")?;
    let coff = pe + 4;
    let sections = usize::from(le16(d, coff + 2).ok_or("truncated COFF header")?);
    let opt_size = usize::from(le16(d, coff + 16).ok_or("truncated COFF header")?);
    let opt = coff + 20;
    let magic = le16(d, opt).ok_or("truncated optional header")?;
    // Data directories start at 96 (PE32) or 112 (PE32+).
    let dirs = match magic {
        0x10b => opt + 96,
        0x20b => opt + 112,
        _ => return Err(format!("unknown optional header magic {magic:#x}")),
    };
    let n_dirs = le32(d, dirs - 4).unwrap_or(0);
    let cert = if n_dirs > 4 && dirs + 4 * 8 + 8 <= opt + opt_size {
        let off = le32(d, dirs + 4 * 8).unwrap_or(0) as usize;
        let len = le32(d, dirs + 4 * 8 + 4).unwrap_or(0) as usize;
        (off > 0 && len > 0 && off.checked_add(len).is_some_and(|e| e <= d.len()))
            .then_some((off, len))
    } else {
        None
    };
    let table = opt + opt_size;
    let mut end = table + sections * 40;
    for s in 0..sections.min(96) {
        let h = table + s * 40;
        let raw_size = le32(d, h + 16).ok_or("truncated section table")? as usize;
        let raw_ptr = le32(d, h + 20).ok_or("truncated section table")? as usize;
        if raw_size > 0 {
            end = end.max(raw_ptr.saturating_add(raw_size));
        }
    }
    if end >= d.len() {
        return Ok(None);
    }
    let mut stop = d.len();
    if let Some((off, len)) = cert {
        if off >= end && off + len == d.len() {
            stop = off;
        }
    }
    Ok((stop > end).then_some((end, stop)))
}
