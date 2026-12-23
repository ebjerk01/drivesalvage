// SPDX-License-Identifier: GPL-3.0-or-later
//! Apple II 5-and-3 GCR sectors (DOS 3.2 and earlier: 13 sectors of 256
//! bytes, 35 tracks).
//!
//! The disk nibbles are read as for 6-and-2 ([`crate::apple2`]), but the
//! older controller ROM allows no two zero bits in a row, which leaves 34
//! nibbles from AA to FF; AA and D5 are reserved, so 32 carry five bits
//! ([`write_table`], *Beneath Apple DOS* figure 3.19).
//!
//! Address field: D5 AA B5 (DOS 3.3 uses 96 here), volume, track, sector
//! and their XOR as 4-and-4 nibble pairs, DE AA EB. Data field: D5 AA AD,
//! 410 five-bit values and a checksum value, DE AA EB.
//!
//! The 410 values (figure 3.18): the bytes are taken in groups of five
//! (A to E); a "primary" area of 256 values holds the top five bits of
//! every byte, in five areas of 51 (all the A bytes, then the B bytes and
//! so on, the last byte's top bits last), and a "secondary" area of 154
//! values holds the low three bits: A2-A0 with D2 and E2, then B2-B0 with
//! D1 and E1, then C2-C0 with D0 and E0, each area 51 values long, and the
//! last byte's low bits in the last value. As with 6-and-2 (figure 3.20,
//! "the concept is the same"), the secondary area is written first, from
//! its last value back to its first, then the primary area from its first
//! value, each value XORed with the one before; the checksum is the last
//! value.
//!
//! Provenance: Don Worth and Pieter Lechner, *Beneath Apple DOS* (1982),
//! chapter 3: the 5-and-3 text and figures 3.17-3.21 (valid nibbles, the
//! write translate table, the prenibble layout, the write order and XOR
//! chain); Jim Sather, *Understanding the Apple II* (1983), ch. 9 (the
//! D5 AA B5 address prologue of DOS 3.2, 410 values plus a 411th as the
//! checksum). Two details are our reading of figure 3.18, which shows the
//! areas but not the walk: the group of bytes 5k..5k+4 is entry k of each
//! area, and the 256th byte goes to the last primary and secondary value.
//! No 13-sector disk or tool was available to confirm them (see
//! docs/FLOPPY.md, Limits). Original code.

use crate::apple2::nibbles;
use crate::mfm::rev_of;
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

/// Sectors per track.
pub const SECTORS: u8 = 13;
/// Five-bit values in a data field, without the checksum.
const VALUES: usize = 410;
/// Groups of five bytes (the 256th byte is extra).
const GROUPS: usize = 51;
/// Most nibbles from an address field to its data field.
const MAX_ADDR_TO_DATA: usize = 64;

/// The 32 disk nibbles of the 5-and-3 code, in order.
pub fn write_table() -> [u8; 32] {
    let mut t = [0u8; 32];
    let mut n = 0;
    for v in 0x80u16..0x100 {
        let v = v as u8;
        let zz = (0..7).any(|i| (v >> i) & 3 == 0);
        if !zz && v != 0xAA && v != 0xD5 {
            t[n] = v;
            n += 1;
        }
    }
    t
}

fn read_table() -> [u8; 256] {
    let mut r = [0xFFu8; 256];
    for (i, &v) in write_table().iter().enumerate() {
        r[usize::from(v)] = i as u8;
    }
    r
}

/// The 410 five-bit values of 256 bytes, in the order they are written
/// (before the XOR chain).
pub fn prenibble(data: &[u8]) -> Vec<u8> {
    let b = |i: usize| data.get(i).copied().unwrap_or(0);
    let mut primary = [0u8; 256];
    let mut secondary = [0u8; 154];
    for k in 0..GROUPS {
        let [a, bb, c, d, e] = [
            b(5 * k),
            b(5 * k + 1),
            b(5 * k + 2),
            b(5 * k + 3),
            b(5 * k + 4),
        ];
        for (area, x) in [a, bb, c, d, e].into_iter().enumerate() {
            primary[area * GROUPS + k] = x >> 3;
        }
        secondary[k] = (a & 7) << 2 | ((d >> 2) & 1) << 1 | ((e >> 2) & 1);
        secondary[GROUPS + k] = (bb & 7) << 2 | ((d >> 1) & 1) << 1 | ((e >> 1) & 1);
        secondary[2 * GROUPS + k] = (c & 7) << 2 | (d & 1) << 1 | (e & 1);
    }
    primary[255] = b(255) >> 3;
    secondary[153] = b(255) & 7;
    secondary
        .iter()
        .rev()
        .chain(primary.iter())
        .copied()
        .collect()
}

/// The 256 bytes of 410 values in written order (the inverse of
/// [`prenibble`]).
pub fn postnibble(v: &[u8]) -> Vec<u8> {
    let at = |i: usize| v.get(i).copied().unwrap_or(0) & 0x1F;
    // Written order: secondary[153] .. secondary[0], primary[0..256].
    let sec = |j: usize| at(153 - j);
    let pri = |j: usize| at(154 + j);
    let mut out = vec![0u8; 256];
    for k in 0..GROUPS {
        let (s0, s1, s2) = (sec(k), sec(GROUPS + k), sec(2 * GROUPS + k));
        out[5 * k] = pri(k) << 3 | s0 >> 2;
        out[5 * k + 1] = pri(GROUPS + k) << 3 | s1 >> 2;
        out[5 * k + 2] = pri(2 * GROUPS + k) << 3 | s2 >> 2;
        out[5 * k + 3] = pri(3 * GROUPS + k) << 3
            | ((s0 >> 1) & 1) << 2
            | ((s1 >> 1) & 1) << 1
            | ((s2 >> 1) & 1);
        out[5 * k + 4] = pri(4 * GROUPS + k) << 3 | (s0 & 1) << 2 | (s1 & 1) << 1 | (s2 & 1);
    }
    out[255] = pri(255) << 3 | (sec(153) & 7);
    out
}

/// The 411 values (XOR chain, checksum last) of 256 bytes.
pub fn encode_values(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VALUES + 1);
    let mut prev = 0u8;
    for v in prenibble(data) {
        out.push(v ^ prev);
        prev = v;
    }
    out.push(prev);
    out
}

/// Decode 411 values: the 256 bytes and whether the checksum matched.
pub fn decode_values(w: &[u8]) -> (Vec<u8>, bool) {
    let mut v = [0u8; VALUES];
    let mut prev = 0u8;
    for (i, x) in v.iter_mut().enumerate() {
        *x = (w.get(i).copied().unwrap_or(0) ^ prev) & 0x1F;
        prev = *x;
    }
    let ok = w.get(VALUES).is_some_and(|&c| c & 0x1F == prev);
    (postnibble(&v), ok)
}

fn four_four(a: u8, b: u8) -> u8 {
    ((a << 1) | 1) & b
}

/// Every sector in the cells. Sector numbers are as on the disk.
pub fn scan(t: &BitTrack) -> Vec<RawSector> {
    let n = nibbles(&t.cells);
    let rt = read_table();
    let mut out: Vec<RawSector> = Vec::new();
    let mut last: Option<(usize, usize)> = None;
    let mut i = 0;
    while i + 3 <= n.len() {
        if n[i].0 != 0xD5 || n[i + 1].0 != 0xAA {
            i += 1;
            continue;
        }
        let pos = n[i].1;
        match n[i + 2].0 {
            0xB5 => {
                let Some(f) = n.get(i + 3..i + 11) else { break };
                let vol = four_four(f[0].0, f[1].0);
                let trk = four_four(f[2].0, f[3].0);
                let sec = four_four(f[4].0, f[5].0);
                let chk = four_four(f[6].0, f[7].0);
                let id_ok = vol ^ trk ^ sec == chk && sec < SECTORS;
                out.push(RawSector {
                    encoding: Encoding::Apple2Gcr13,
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
                let Some(f) = n.get(i + 3..i + 3 + VALUES + 1) else {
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
                        v & 0x1F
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
                i += if crc_ok { 3 + VALUES + 1 } else { 3 };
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
        // Beneath Apple DOS, figure 3.19.
        assert_eq!(
            write_table(),
            [
                0xAB, 0xAD, 0xAE, 0xAF, 0xB5, 0xB6, 0xB7, 0xBA, 0xBB, 0xBD, 0xBE, 0xBF, 0xD6, 0xD7,
                0xDA, 0xDB, 0xDD, 0xDE, 0xDF, 0xEA, 0xEB, 0xED, 0xEE, 0xEF, 0xF5, 0xF6, 0xF7, 0xFA,
                0xFB, 0xFD, 0xFE, 0xFF
            ]
        );
        let data: Vec<u8> = (0..256u32).map(|i| (i * 89 + 3) as u8).collect();
        let p = prenibble(&data);
        assert_eq!(p.len(), 410);
        assert!(p.iter().all(|&v| v < 32));
        assert_eq!(postnibble(&p), data);
        // Byte 0 (an A byte): top bits first in the primary area, low bits
        // at the top of secondary area 0, written last of the secondary.
        let mut one = vec![0u8; 256];
        one[0] = 0b1010_1101;
        let p = prenibble(&one);
        assert_eq!(p[154], 0b10101);
        assert_eq!(p[153], 0b101 << 2);
        let w = encode_values(&data);
        assert_eq!(w.len(), 411);
        assert_eq!(decode_values(&w), (data.clone(), true));
        let mut bad = w.clone();
        bad[200] ^= 4;
        assert!(!decode_values(&bad).1);
    }
}
