// SPDX-License-Identifier: GPL-3.0-or-later
//! IBM 3740 FM sectors (8" single density, early 5.25" and 3" formats).
//!
//! FM records every data bit as a clock cell (always 1) and a data cell.
//! Address marks are data bytes written with clock pattern C7 instead of
//! FF: ID mark FE, data mark FB, deleted data mark F8 (D7 clock for the
//! index mark FC). The field layout is the same as MFM (ID: cylinder, head,
//! record, size code, CRC); the CRC is CCITT preset to all ones over the
//! mark and the field.
//!
//! Provenance: ECMA-59 / ISO 7065 (8" single density track format) and
//! ECMA-66; the uPD765 and WD FD179x data sheets' description of the IBM
//! 3740 format. Original code.

use crate::crc;
use crate::mfm::{bytes_at, rev_of};
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

const MAX_ID_TO_DATA: usize = 1200;

/// The 16 cells of data byte `data` written with clock byte `clock`.
pub const fn mark_cells(data: u8, clock: u8) -> u16 {
    let mut w = 0u16;
    let mut k = 0;
    while k < 8 {
        let bit = 7 - k;
        w = (w << 2) | (((clock >> bit) & 1) as u16) << 1 | ((data >> bit) & 1) as u16;
        k += 1;
    }
    w
}

const IDAM: u16 = mark_cells(0xFE, 0xC7);
const DAMS: [(u16, u8); 4] = [
    (mark_cells(0xFB, 0xC7), 0xFB),
    (mark_cells(0xFA, 0xC7), 0xFA),
    (mark_cells(0xF8, 0xC7), 0xF8),
    (mark_cells(0xF9, 0xC7), 0xF9),
];

/// Every sector ID and data field in the cells.
pub fn scan(t: &BitTrack) -> Vec<RawSector> {
    let c = &t.cells;
    let mut out: Vec<RawSector> = Vec::new();
    let mut last_id: Option<(usize, usize)> = None;
    let mut sr: u16 = 0;
    let mut i = 0usize;
    while i < c.len() {
        sr = (sr << 1) | u16::from(c[i] & 1);
        i += 1;
        let start = i.wrapping_sub(16);
        if i < 16 {
            continue;
        }
        if sr == IDAM {
            let Some(f) = bytes_at(c, i, 6) else { break };
            let id_ok = crc::fm_field(0xFE, &f) == 0;
            out.push(RawSector {
                encoding: Encoding::IbmFm,
                cyl: f[0],
                head: f[1],
                sector: f[2],
                size_code: f[3],
                id_ok,
                data: None,
                cell_pos: start,
                rev: rev_of(&t.index, start),
            });
            last_id = Some((i + 96, out.len() - 1));
            i += 96;
            sr = 0;
        } else if let Some(&(_, mark)) = DAMS.iter().find(|(w, _)| *w == sr) {
            let Some((end, k)) = last_id.take() else {
                continue;
            };
            if start < end || start - end > MAX_ID_TO_DATA || out[k].data.is_some() {
                continue;
            }
            let size = 128usize << out[k].size_code.min(7);
            let Some(bytes) = bytes_at(c, i, size + 2) else {
                break;
            };
            let crc_ok = crc::fm_field(mark, &bytes) == 0;
            out[k].data = Some(RawData {
                bytes,
                mark,
                deleted: mark == 0xF8 || mark == 0xF9,
                crc_ok,
                rev: rev_of(&t.index, start),
            });
            if crc_ok {
                i += (size + 2) * 16;
                sr = 0;
            }
        }
    }
    out
}

/// Does a data field (payload and CRC) check?
pub fn verify(mark: u8, bytes: &[u8]) -> bool {
    bytes.len() >= 2 && crc::fm_field(mark, bytes) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks() {
        assert_eq!(IDAM, 0xF57E);
        assert_eq!(mark_cells(0xFB, 0xC7), 0xF56F);
        assert_eq!(mark_cells(0xF8, 0xC7), 0xF56A);
        assert_eq!(mark_cells(0xFC, 0xD7), 0xF77A);
        assert_eq!(mark_cells(0x00, 0xFF), 0xAAAA);
    }
}
