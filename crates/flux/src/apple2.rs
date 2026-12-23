// SPDX-License-Identifier: GPL-3.0-or-later
//! Apple II 6-and-2 GCR sectors (DOS 3.3, ProDOS: 16 sectors of 256 bytes,
//! 35 tracks).
//!
//! The Disk II controller has no clock bits: a 4 us cell with a flux
//! transition is a 1. A "disk byte" (nibble) starts with a 1 bit and is
//! eight bits long; leading zeros are skipped, which is how the 10-bit
//! self-sync bytes (FF and two zeros) bring the reader into step. Valid
//! data nibbles have the top bit set, at least two adjacent ones below it
//! and at most one pair of adjacent zeros; AA and D5 are reserved, which
//! leaves 64 values for 6-bit numbers.
//!
//! Address field: D5 AA 96, volume, track, sector and checksum (their XOR),
//! each as two "4-and-4" nibbles (odd bits | AA, then even bits | AA),
//! then DE AA EB. Data field: D5 AA AD, 342 six-bit values and a checksum
//! nibble, then DE AA EB. The 342 values are 86 values holding the low two
//! bits of the bytes (bits swapped; byte i, i + 86 and i + 172 in bits 0-1,
//! 2-3 and 4-5 of value i), in order, then the high six bits
//! of the 256 bytes in order; each is written XORed with the one before,
//! and the checksum is the last value.
//!
//! DOS 3.3 and ProDOS store logical sectors at different physical sector
//! numbers (software interleave); [`DOS_ORDER`] and [`PRODOS_ORDER`] give
//! the logical sector of each physical one, for `.do`/`.dsk` and `.po`
//! image order.
//!
//! Provenance: Don Worth and Pieter Lechner, *Beneath Apple DOS* (1981),
//! chapter 3 "Diskette Formatting" (nibbles, address and data fields,
//! 6-and-2 encoding, the DOS 3.3 sector interleave); *Beneath Apple
//! ProDOS* (block-to-sector order). The order of the 86 low-bit values and
//! both interleave tables were confirmed against Greaseweazle's `gw
//! convert` output (black box). Original code.

use crate::mfm::rev_of;
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

/// Logical sector of each physical sector, DOS 3.3 order.
pub const DOS_ORDER: [u8; 16] = [0, 7, 14, 6, 13, 5, 12, 4, 11, 3, 10, 2, 9, 1, 8, 15];
/// Logical sector of each physical sector, ProDOS order.
pub const PRODOS_ORDER: [u8; 16] = [0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15];

/// The 64 disk nibbles of the 6-and-2 code, in order.
pub fn write_table() -> [u8; 64] {
    let mut t = [0u8; 64];
    let mut n = 0;
    for v in 0x80u16..0x100 {
        let v = v as u8;
        let pairs = |want: u8, from: u32| {
            (from..7)
                .filter(|&i| (v >> (7 - i)) & 1 == want && (v >> (6 - i)) & 1 == want)
                .count()
        };
        if pairs(0, 0) <= 1 && pairs(1, 1) >= 1 && v != 0xAA && v != 0xD5 {
            t[n] = v;
            n += 1;
        }
    }
    t
}

pub(crate) fn read_table() -> [u8; 256] {
    let mut r = [0xFFu8; 256];
    for (i, &v) in write_table().iter().enumerate() {
        r[usize::from(v)] = i as u8;
    }
    r
}

fn swap2(x: u8) -> u8 {
    ((x & 1) << 1) | ((x >> 1) & 1)
}

/// The 343 six-bit values (chain-encoded, checksum last) of 256 bytes.
pub fn encode_values(data: &[u8]) -> Vec<u8> {
    let mut aux = [0u8; 86];
    for (i, a) in aux.iter_mut().enumerate() {
        let mut v = swap2(data[i] & 3) | swap2(data[i + 86] & 3) << 2;
        if i + 172 < 256 {
            v |= swap2(data[i + 172] & 3) << 4;
        }
        *a = v;
    }
    let vals: Vec<u8> = aux
        .iter()
        .copied()
        .chain(data.iter().map(|&b| b >> 2))
        .collect();
    let mut out = Vec::with_capacity(343);
    let mut prev = 0u8;
    for v in vals {
        out.push(v ^ prev);
        prev = v;
    }
    out.push(prev);
    out
}

/// Decode 343 six-bit values: the 256 bytes and whether the checksum
/// matched.
pub fn decode_values(w: &[u8]) -> (Vec<u8>, bool) {
    let mut v = [0u8; 342];
    let mut prev = 0u8;
    for (i, x) in v.iter_mut().enumerate() {
        *x = (w.get(i).copied().unwrap_or(0) ^ prev) & 0x3F;
        prev = *x;
    }
    let ok = w.get(342).is_some_and(|&c| c & 0x3F == prev);
    let data = (0..256)
        .map(|k| {
            let aux = v[k % 86];
            (v[86 + k] << 2) | swap2((aux >> (2 * (k / 86))) & 3)
        })
        .collect();
    (data, ok)
}

/// Disk nibbles and the cell position where each starts.
pub fn nibbles(cells: &[u8]) -> Vec<(u8, usize)> {
    let mut out = Vec::with_capacity(cells.len() / 8);
    let mut reg = 0u8;
    let mut start = 0;
    for (i, &c) in cells.iter().enumerate() {
        if reg == 0 {
            if c & 1 == 0 {
                continue;
            }
            start = i;
        }
        reg = (reg << 1) | (c & 1);
        if reg & 0x80 != 0 {
            out.push((reg, start));
            reg = 0;
        }
    }
    out
}

fn four_four(a: u8, b: u8) -> u8 {
    ((a << 1) | 1) & b
}

/// Most nibbles from an address field to its data field.
const MAX_ADDR_TO_DATA: usize = 64;

/// Every sector in the cells. Sector numbers are physical.
pub fn scan(t: &BitTrack) -> Vec<RawSector> {
    let n = nibbles(&t.cells);
    let rt = read_table();
    let mut out: Vec<RawSector> = Vec::new();
    let mut last: Option<(usize, usize)> = None; // (nibble index after address, out index)
    let mut i = 0;
    while i + 3 <= n.len() {
        if n[i].0 != 0xD5 || n[i + 1].0 != 0xAA {
            i += 1;
            continue;
        }
        let pos = n[i].1;
        match n[i + 2].0 {
            0x96 => {
                let Some(f) = n.get(i + 3..i + 11) else { break };
                let vol = four_four(f[0].0, f[1].0);
                let trk = four_four(f[2].0, f[3].0);
                let sec = four_four(f[4].0, f[5].0);
                let chk = four_four(f[6].0, f[7].0);
                let id_ok = vol ^ trk ^ sec == chk && sec < 16;
                out.push(RawSector {
                    encoding: Encoding::Apple2Gcr,
                    cyl: trk,
                    head: 0,
                    sector: sec,
                    size_code: 1,
                    id_ok,
                    data: None,
                    cell_pos: pos,
                    rev: rev_of(&t.index, pos),
                });
                last = Some((i + 11, out.len() - 1));
                i += 11;
            }
            0xAD => {
                let Some((after, k)) = last.take() else {
                    i += 3;
                    continue;
                };
                if i < after || i - after > MAX_ADDR_TO_DATA || out[k].data.is_some() {
                    i += 3;
                    continue;
                }
                let Some(f) = n.get(i + 3..i + 3 + 343) else {
                    break;
                };
                let mut valid = true;
                let w: Vec<u8> = f
                    .iter()
                    .map(|&(b, _)| {
                        let v = rt[usize::from(b)];
                        if v == 0xFF {
                            valid = false;
                        }
                        v & 0x3F
                    })
                    .collect();
                let (bytes, sum_ok) = decode_values(&w);
                let crc_ok = valid && sum_ok;
                out[k].data = Some(RawData {
                    bytes,
                    mark: 0,
                    deleted: false,
                    crc_ok,
                    rev: rev_of(&t.index, pos),
                });
                i += if crc_ok { 346 } else { 3 };
            }
            _ => i += 1,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_and_values() {
        let t = write_table();
        assert_eq!(t[0], 0x96);
        assert_eq!(t[63], 0xFF);
        assert!(t.windows(2).all(|w| w[0] < w[1]));
        let data: Vec<u8> = (0..256u32).map(|i| (i * 37 + 11) as u8).collect();
        let w = encode_values(&data);
        assert_eq!(w.len(), 343);
        assert!(w.iter().all(|&v| v < 64));
        let (d, ok) = decode_values(&w);
        assert!(ok);
        assert_eq!(d, data);
        let mut bad = w.clone();
        bad[100] ^= 1;
        assert!(!decode_values(&bad).1);
        let mut inv = [0u8; 16];
        for (p, &l) in DOS_ORDER.iter().enumerate() {
            inv[usize::from(l)] = p as u8;
        }
        assert_eq!(inv, [0, 13, 11, 9, 7, 5, 3, 1, 14, 12, 10, 8, 6, 4, 2, 15]);
    }
}
