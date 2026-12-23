// SPDX-License-Identifier: GPL-3.0-or-later
//! Commodore 1541 GCR sectors (C64 and VIC-20 5.25" disks, `.d64`).
//!
//! The 1541 writes 35 tracks (40 on some disks), numbered from 1, at a
//! constant 300 rpm in four speed zones: tracks 1-17 hold 21 sectors at
//! 307.7 kbit/s (16 MHz / 4 / 13), 18-24 19 sectors at 285.7 kbit/s
//! (/ 14), 25-30 18 sectors at 266.7 kbit/s (/ 15) and 31-40 17 sectors
//! at 250 kbit/s (/ 16). Sectors are numbered from 0 and hold 256 bytes.
//!
//! Every byte is written as two 5-bit group codes (high nibble first,
//! [`GCR`]), so no more than two zero bits ever follow each other and a
//! run of ten or more one bits, which no data can contain, is a sync
//! mark. Each sector is a header block and a data block, each after a
//! sync of (usually) 40 one bits: the header block is 8 bytes (10 GCR
//! bytes): 08, checksum (the XOR of sector, track and the two disk ID
//! bytes), sector, track, ID byte 2, ID byte 1, 0F, 0F; then a gap of 9
//! bytes of 55 (not GCR coded); the data block is 260 bytes (325 GCR
//! bytes): 07, the 256 data bytes, their XOR, 00, 00.
//!
//! Provenance: Peter Schepers, `D64.TXT` and `G64.TXT` (zones, sectors per
//! track, sync, header and data block layout, checksums, the D64 layout and
//! error codes; ist.uwaterloo.ca/~schepers/formats); the VICE manual
//! chapter "The emulator file formats" (D64, G64); Wikipedia, "Group
//! coded recording" (the Commodore 4-to-5 code table, citing Hildon 1985)
//! and "Commodore 1541" (speed zone divisors and bit rates). The code table
//! is confirmed by the block markers G64.TXT gives in GCR (08 is 52..., 07
//! is 55...) and by decoding `gw convert` output (black box). Original
//! code.

use crate::mfm::rev_of;
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

/// The 5-bit code of each 4-bit value.
pub const GCR: [u8; 16] = [
    0x0A, 0x0B, 0x12, 0x13, 0x0E, 0x0F, 0x16, 0x17, 0x09, 0x19, 0x1A, 0x1B, 0x0D, 0x1D, 0x1E, 0x15,
];

/// Header block marker.
pub const HEADER_ID: u8 = 0x08;
/// Data block marker.
pub const DATA_ID: u8 = 0x07;
/// Cells of a header block (8 bytes).
const HEADER_CELLS: usize = 80;
/// Most cells from the end of a header to the start of its data block
/// (gap of 9 bytes, a 40-bit sync; generous for drives that wrote more).
const MAX_HEADER_TO_DATA: usize = 800;
/// Highest track number (1-based) accepted in a header.
pub const MAX_TRACK: u8 = 42;

/// Sectors on a track (1-based track number, as in the header).
pub fn sectors_on(track: u8) -> u8 {
    match track {
        0..=17 => 21,
        18..=24 => 19,
        25..=30 => 18,
        _ => 17,
    }
}

/// The 1541 speed zone of a track: 3 (tracks 1-17, fastest bit rate) to 0.
pub fn zone(track: u8) -> u8 {
    match track {
        0..=17 => 3,
        18..=24 => 2,
        25..=30 => 1,
        _ => 0,
    }
}

/// The bit cell of a speed zone, nanoseconds: 16 MHz / 4 / (16 - zone).
pub fn zone_cell_ns(zone: u8) -> f64 {
    f64::from(16 - u16::from(zone.min(3))) * 250.0
}

fn read_table() -> [u8; 32] {
    let mut r = [0xFFu8; 32];
    for (i, &v) in GCR.iter().enumerate() {
        r[usize::from(v)] = i as u8;
    }
    r
}

/// Append the GCR cells of `bytes`.
pub fn encode_cells(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        for code in [GCR[usize::from(b >> 4)], GCR[usize::from(b & 15)]] {
            for k in (0..5).rev() {
                out.push((code >> k) & 1);
            }
        }
    }
}

/// Decode `n` bytes from the cells at `pos`: the bytes and whether every
/// group code was valid. `None` when the cells end first.
pub fn decode_cells(c: &[u8], pos: usize, n: usize) -> Option<(Vec<u8>, bool)> {
    let cells = c.get(pos..pos.checked_add(n.checked_mul(10)?)?)?;
    let rt = read_table();
    let mut valid = true;
    let mut out = Vec::with_capacity(n);
    for byte in cells.chunks(10) {
        let mut v = 0u8;
        for half in byte.chunks(5) {
            let code = half.iter().fold(0u8, |a, &x| (a << 1) | (x & 1));
            let nib = rt[usize::from(code)];
            if nib == 0xFF {
                valid = false;
            }
            v = (v << 4) | (nib & 15);
        }
        out.push(v);
    }
    Some((out, valid))
}

fn xor(b: &[u8]) -> u8 {
    b.iter().fold(0, |a, &x| a ^ x)
}

/// The block positions (cell index of the first cell after a sync of ten
/// or more one bits).
fn blocks(c: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut ones = 0usize;
    for (i, &x) in c.iter().enumerate() {
        if x & 1 == 1 {
            ones += 1;
        } else {
            if ones >= 10 {
                out.push(i);
            }
            ones = 0;
        }
    }
    out
}

/// Every sector in the cells. The cylinder is the header's track minus
/// one; the data bytes are the 256 data bytes followed by the stored
/// checksum.
pub fn scan(t: &BitTrack) -> Vec<RawSector> {
    let c = &t.cells;
    let mut out: Vec<RawSector> = Vec::new();
    let mut last: Option<(usize, usize)> = None; // (cell after header, out index)
    for p in blocks(c) {
        let Some((first, _)) = decode_cells(c, p, 1) else {
            break;
        };
        match first[0] {
            HEADER_ID => {
                let Some((h, valid)) = decode_cells(c, p, 8) else {
                    break;
                };
                let (sum, sector, track, id2, id1) = (h[1], h[2], h[3], h[4], h[5]);
                let id_ok = valid
                    && sum == sector ^ track ^ id2 ^ id1
                    && (1..=MAX_TRACK).contains(&track)
                    && sector < sectors_on(track);
                out.push(RawSector {
                    encoding: Encoding::C64Gcr,
                    cyl: track.wrapping_sub(1),
                    head: 0,
                    sector,
                    size_code: 1,
                    id_ok,
                    data: None,
                    cell_pos: p,
                    rev: rev_of(&t.index, p),
                });
                last = Some((p + HEADER_CELLS, out.len() - 1));
            }
            DATA_ID => {
                let Some((after, k)) = last.take() else {
                    continue;
                };
                if p < after || p - after > MAX_HEADER_TO_DATA || out[k].data.is_some() {
                    continue;
                }
                let Some((d, valid)) = decode_cells(c, p, 260) else {
                    break;
                };
                let mut bytes = d[1..257].to_vec();
                bytes.push(d[257]);
                let crc_ok = valid && xor(&d[1..257]) == d[257];
                out[k].data = Some(RawData {
                    bytes,
                    mark: DATA_ID,
                    deleted: false,
                    crc_ok,
                    rev: rev_of(&t.index, p),
                });
            }
            _ => {}
        }
    }
    out
}

/// The header block of a sector (8 bytes).
pub fn header_block(track: u8, sector: u8, id: [u8; 2]) -> [u8; 8] {
    let (id1, id2) = (id[0], id[1]);
    [
        HEADER_ID,
        sector ^ track ^ id2 ^ id1,
        sector,
        track,
        id2,
        id1,
        0x0F,
        0x0F,
    ]
}

/// The data block of a sector (260 bytes) with the checksum of `sum_of`.
pub fn data_block(data: &[u8], sum_of: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(260);
    b.push(DATA_ID);
    b.extend_from_slice(data);
    b.resize(257, 0);
    b.push(xor(sum_of));
    b.extend_from_slice(&[0, 0]);
    b
}

/// Total blocks of a D64 with `tracks` tracks (683 for 35, 768 for 40).
pub fn d64_sectors(tracks: u8) -> usize {
    (1..=tracks).map(|t| usize::from(sectors_on(t))).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_layout() {
        // No code has more than two zeros in a row, at either end with a
        // neighbour, and the markers come out as G64.TXT prints them.
        for &a in &GCR {
            for &b in &GCR {
                let w = (u16::from(a) << 5) | u16::from(b);
                for k in 0..8 {
                    assert_ne!((w >> k) & 7, 0, "{a:05b} {b:05b}");
                }
            }
        }
        let mut c = Vec::new();
        encode_cells(&[0x08], &mut c);
        let w = c.iter().take(8).fold(0u8, |a, &x| (a << 1) | x);
        assert_eq!(w, 0x52);
        c.clear();
        encode_cells(&[0x07], &mut c);
        let w = c.iter().take(8).fold(0u8, |a, &x| (a << 1) | x);
        assert_eq!(w, 0x55);
        let data: Vec<u8> = (0..=255).collect();
        c.clear();
        encode_cells(&data, &mut c);
        assert_eq!(decode_cells(&c, 0, 256), Some((data, true)));
        assert_eq!(decode_cells(&c, 5, 256), None);
        assert_eq!(d64_sectors(35), 683);
        assert_eq!(d64_sectors(40), 768);
        assert_eq!(zone_cell_ns(zone(1)), 3250.0);
        assert_eq!(zone_cell_ns(zone(35)), 4000.0);
    }
}
