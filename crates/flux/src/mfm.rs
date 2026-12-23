// SPDX-License-Identifier: GPL-3.0-or-later
//! IBM System/34 MFM sectors (PC, Atari ST, Amstrad, MSX, CP/M).
//!
//! MFM records each data bit as a clock cell and a data cell; the clock
//! cell is 1 only between two zero data bits. The address marks are
//! preceded by three A1 bytes written with one clock missing (cells
//! `0x4489`), which ordinary data cannot produce. After the sync come the
//! mark and its field: ID address mark FE with cylinder, head, record and
//! size code N (sector length 128 << N) and a CRC; data address mark FB
//! (F8 deleted data) with the sector data and a CRC. The CRC is CCITT
//! preset to all ones over the A1 bytes, the mark and the field.
//!
//! Provenance: ECMA-70 (5.25" 48 tpi), ECMA-125 (3.5" 80 tpi), ISO 8860
//! (3.5" 1.0 MB unformatted) track format clauses; the uPD765 data sheet's
//! description of the System 34 track format. Original code.

use crate::crc;
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

/// The MFM cell pattern of A1 with a missing clock.
pub const SYNC: u16 = 0x4489;
/// Most cells from the end of an ID field to its data mark (gap 2 is 22
/// bytes, then 12 sync bytes and the marks: about 600 cells).
const MAX_ID_TO_DATA: usize = 1600;

/// The 16 cells at `pos` as a word, first cell in the top bit.
pub(crate) fn word_at(c: &[u8], pos: usize) -> Option<u16> {
    let s = c.get(pos..pos.checked_add(16)?)?;
    Some(s.iter().fold(0u16, |w, &b| (w << 1) | u16::from(b & 1)))
}

/// The data byte whose clock and data cells start at `pos` (data cells are
/// the second of each pair).
pub(crate) fn byte_at(c: &[u8], pos: usize) -> Option<u8> {
    let s = c.get(pos..pos.checked_add(16)?)?;
    Some((0..8).fold(0u8, |b, k| (b << 1) | (s[2 * k + 1] & 1)))
}

/// `n` data bytes from `pos`.
pub(crate) fn bytes_at(c: &[u8], pos: usize, n: usize) -> Option<Vec<u8>> {
    let end = pos.checked_add(n.checked_mul(16)?)?;
    if end > c.len() {
        return None;
    }
    Some((0..n).filter_map(|k| byte_at(c, pos + 16 * k)).collect())
}

/// The revolution a cell position belongs to: 0 before the first index
/// pulse (or the first revolution when the capture starts at the index).
pub(crate) fn rev_of(index: &[usize], pos: usize) -> usize {
    let n = index.partition_point(|&i| i <= pos);
    if index.first() == Some(&0) {
        n.saturating_sub(1)
    } else {
        n
    }
}

/// Is `mark` a data address mark (normal or deleted)?
fn data_mark(mark: u8) -> Option<bool> {
    match mark {
        0xFB | 0xFA => Some(false),
        0xF8 | 0xF9 => Some(true),
        _ => None,
    }
}

/// Every sector ID and data field in the cells, in the order found.
pub fn scan(t: &BitTrack) -> Vec<RawSector> {
    let c = &t.cells;
    let mut out: Vec<RawSector> = Vec::new();
    let mut last_id: Option<(usize, usize)> = None; // (end cell, index in out)
    let mut sr: u16 = 0;
    let mut i = 0usize;
    while i < c.len() {
        sr = (sr << 1) | u16::from(c[i] & 1);
        i += 1;
        if sr != SYNC {
            continue;
        }
        let start = i - 16;
        let mut p = i;
        let mut n = 1;
        while n < 4 && word_at(c, p) == Some(SYNC) {
            p += 16;
            n += 1;
        }
        let Some(mark) = byte_at(c, p) else { break };
        let body = p + 16;
        if mark == 0xFE {
            let Some(f) = bytes_at(c, body, 6) else { break };
            let id_ok = crc::mfm_field(0xFE, &f) == 0;
            out.push(RawSector {
                encoding: Encoding::IbmMfm,
                cyl: f[0],
                head: f[1],
                sector: f[2],
                size_code: f[3],
                id_ok,
                data: None,
                cell_pos: start,
                rev: rev_of(&t.index, start),
            });
            last_id = Some((body + 96, out.len() - 1));
            i = body + 96;
            sr = 0;
        } else if let Some(deleted) = data_mark(mark) {
            let Some((end, k)) = last_id.take() else {
                continue;
            };
            if start < end || start - end > MAX_ID_TO_DATA || out[k].data.is_some() {
                continue;
            }
            let size = 128usize << out[k].size_code.min(7);
            let Some(bytes) = bytes_at(c, body, size + 2) else {
                break;
            };
            let crc_ok = crc::mfm_field(mark, &bytes) == 0;
            out[k].data = Some(RawData {
                bytes,
                mark,
                deleted,
                crc_ok,
                rev: rev_of(&t.index, start),
            });
            if crc_ok {
                i = body + (size + 2) * 16;
                sr = 0;
            }
        }
    }
    out
}

/// Does a data field (payload and its two CRC bytes) check?
pub fn verify(mark: u8, bytes: &[u8]) -> bool {
    bytes.len() >= 2 && crc::mfm_field(mark, bytes) == 0
}
