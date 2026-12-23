// SPDX-License-Identifier: GPL-3.0-or-later
//! Macintosh (and Apple IIgs) 3.5" GCR sectors: 400K single sided, 800K
//! double sided.
//!
//! Zoned constant angular velocity: 80 tracks in five zones of 16 tracks
//! with 12, 11, 10, 9 and 8 sectors of 512 bytes; the drive turns faster
//! towards the centre (about 394 to 590 rpm) so that the bit cell stays
//! about 2 us. The nibbles are the Apple II 6-and-2 disk bytes
//! ([`crate::apple2::write_table`]), read the same way (self-sync FF
//! bytes, a nibble starts with a 1).
//!
//! Address field: D5 AA 96, then five 6-and-2 values: the track's low six
//! bits, the sector, the side byte (bit 5 the side, bits 0-4 the track's
//! high bits), the format byte (02 single sided, 22 double sided; the low
//! bits the interleave) and the XOR of those four; then DE AA. Data field:
//! D5 AA AD, the sector number, 699 values that carry 524 bytes (12 tag
//! bytes, then the 512 data bytes) and 4 values of checksum, then DE AA.
//! The bytes go in groups of three (the last group has two): one value
//! with the top two bits of each, then the low six bits of each. Before
//! that, each byte is XORed with one of three running sums that are
//! rotated and added with carries ([`encode`]); the checksum is the three
//! sums. Sectors are interleaved 2:1 on the track; images (and logical
//! blocks) go track by track, side 0 then side 1 of each cylinder, sectors
//! in number order.
//!
//! Provenance: Wikipedia, "Macintosh External Disk Drive" (five zones of
//! 16 tracks, 12 down to 8 sectors) and "Group coded recording" (6-and-2
//! on the 3.5" disks); *Guide to the Macintosh Family Hardware*, 2nd ed.,
//! ch. 9 (variable speed, three data bytes as four disk bytes); Steve
//! Chamberlin, "Crazy Disk Encoding Schemes" (bigmessowires.com, 2011:
//! address and data field structure, the three running sums with a
//! stride of three, rotated with carry); the DiskCopy 4.2 description
//! (format byte values). The field values, the order of the checksum
//! sums, the tag-first byte order, the 2:1 interleave and the image order
//! were confirmed by decoding `gw convert` output (black box, random
//! images). Original code.

use crate::apple2::{nibbles, read_table, write_table};
use crate::mfm::rev_of;
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

/// Bytes in a data field: tags then data.
pub const FIELD: usize = 524;
/// Tag bytes per sector.
pub const TAGS: usize = 12;
/// Nibbles of encoded data plus checksum.
const VALUES: usize = 699 + 4;
/// Most nibbles from an address field to its data field.
const MAX_ADDR_TO_DATA: usize = 64;
/// Rotation speed of each zone, rpm (nominal values; the decoder measures
/// the cell of every track itself).
pub const ZONE_RPM: [f64; 5] = [394.0, 429.0, 472.0, 525.0, 590.0];
/// Nominal bit cell, nanoseconds.
pub const CELL_NS: f64 = 2000.0;

/// Sectors on a track (cylinder 0-79).
pub fn sectors_on(cyl: u16) -> u8 {
    12 - (cyl / 16).min(4) as u8
}

/// Physical order of the sectors of a track (2:1 interleave).
pub fn interleave(n: u8) -> Vec<u8> {
    let n = usize::from(n);
    let mut slots = vec![None; n];
    let mut pos = 0usize;
    for s in 0..n {
        while slots[pos % n].is_some() {
            pos += 1;
        }
        slots[pos % n] = Some(s as u8);
        pos += 2;
    }
    slots.into_iter().flatten().collect()
}

/// Encode tags plus data (524 bytes): 699 six-bit values, then the four
/// checksum values.
pub fn encode(field: &[u8]) -> Vec<u8> {
    let mut src = field.to_vec();
    src.resize(FIELD, 0);
    let (mut c1, mut c2, mut c3) = (0u32, 0u32, 0u32);
    let mut out = Vec::with_capacity(VALUES);
    let mut i = 0;
    loop {
        c1 = (c1 & 0xFF) << 1;
        if c1 & 0x100 != 0 {
            c1 |= 1;
        }
        let cy = c1 >> 8;
        c1 &= 0xFF;
        let v = u32::from(src[i]);
        i += 1;
        c3 += v + cy;
        let a = v ^ c1;
        let cy = c3 >> 8;
        c3 &= 0xFF;
        let v = u32::from(src[i]);
        i += 1;
        c2 += v + cy;
        let b = v ^ c3;
        let c = if i < FIELD {
            let cy = c2 >> 8;
            c2 &= 0xFF;
            let v = u32::from(src[i]);
            i += 1;
            c1 += v + cy;
            Some(v ^ c2)
        } else {
            None
        };
        let hi = ((a >> 2) & 0x30) | ((b >> 4) & 0x0C) | c.map_or(0, |c| (c >> 6) & 3);
        out.extend([hi, a & 0x3F, b & 0x3F].map(|x| x as u8));
        match c {
            Some(c) => out.push((c & 0x3F) as u8),
            None => break,
        }
    }
    let (s1, s2, s3) = (c1 & 0xFF, c2 & 0xFF, c3 & 0xFF);
    let hi = ((s3 >> 2) & 0x30) | ((s2 >> 4) & 0x0C) | ((s1 >> 6) & 3);
    out.extend([hi, s3 & 0x3F, s2 & 0x3F, s1 & 0x3F].map(|x| x as u8));
    out
}

/// Decode 703 six-bit values: the 524 bytes (tags first), the checksum
/// stored and the checksum computed (each as the three sums c3, c2, c1).
pub fn decode(w: &[u8]) -> (Vec<u8>, [u8; 3], [u8; 3]) {
    let val = |k: usize| u32::from(w.get(k).copied().unwrap_or(0) & 0x3F);
    let (mut c1, mut c2, mut c3) = (0u32, 0u32, 0u32);
    let mut out = Vec::with_capacity(FIELD);
    let mut k = 0;
    while out.len() < FIELD {
        let hi = val(k);
        let a = val(k + 1) | ((hi << 2) & 0xC0);
        let b = val(k + 2) | ((hi << 4) & 0xC0);
        let last = out.len() + 2 >= FIELD;
        c1 = (c1 & 0xFF) << 1;
        if c1 & 0x100 != 0 {
            c1 |= 1;
        }
        let cy = c1 >> 8;
        c1 &= 0xFF;
        let v = a ^ c1;
        c3 += v + cy;
        out.push(v as u8);
        let cy = c3 >> 8;
        c3 &= 0xFF;
        let v = b ^ c3;
        c2 += v + cy;
        out.push(v as u8);
        if last {
            k += 3;
            break;
        }
        let c = val(k + 3) | ((hi << 6) & 0xC0);
        let cy = c2 >> 8;
        c2 &= 0xFF;
        let v = c ^ c2;
        c1 += v + cy;
        out.push(v as u8);
        k += 4;
    }
    let hi = val(k);
    let stored = [
        (val(k + 1) | ((hi << 2) & 0xC0)) as u8,
        (val(k + 2) | ((hi << 4) & 0xC0)) as u8,
        (val(k + 3) | ((hi << 6) & 0xC0)) as u8,
    ];
    let computed = [(c3 & 0xFF) as u8, (c2 & 0xFF) as u8, (c1 & 0xFF) as u8];
    (out, stored, computed)
}

/// The sector payload as the vote keeps it: 512 data bytes, the 12 tag
/// bytes, the 3 stored checksum bytes.
fn payload(field: &[u8], stored: [u8; 3]) -> Vec<u8> {
    let mut b = Vec::with_capacity(FIELD + 3);
    b.extend_from_slice(&field[TAGS..FIELD]);
    b.extend_from_slice(&field[..TAGS]);
    b.extend_from_slice(&stored);
    b
}

/// Does a payload (data, tags, stored checksum) check?
pub fn verify(bytes: &[u8]) -> bool {
    if bytes.len() != FIELD + 3 {
        return false;
    }
    let mut field = bytes[512..FIELD].to_vec();
    field.extend_from_slice(&bytes[..512]);
    let w = encode(&field);
    let (_, _, computed) = decode(&w);
    computed == bytes[FIELD..FIELD + 3]
}

/// Every sector in the cells. The data bytes are the 512 data bytes, the
/// 12 tag bytes and the 3 stored checksum bytes.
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
            0x96 => {
                let Some(f) = n.get(i + 3..i + 8) else { break };
                let v: Vec<u8> = f.iter().map(|&(b, _)| rt[usize::from(b)]).collect();
                let valid = v.iter().all(|&x| x != 0xFF);
                let v: Vec<u8> = v.iter().map(|&x| x & 0x3F).collect();
                let (trk, sec, side, fmt, sum) = (v[0], v[1], v[2], v[3], v[4]);
                let cyl = u16::from(trk) | (u16::from(side & 0x1F) << 6);
                let id_ok = valid && trk ^ sec ^ side ^ fmt == sum && sec < 12 && cyl < 80;
                out.push(RawSector {
                    encoding: Encoding::MacGcr,
                    cyl: cyl.min(255) as u8,
                    head: (side >> 5) & 1,
                    sector: sec,
                    size_code: 2,
                    id_ok,
                    data: None,
                    cell_pos: pos,
                    rev: rev_of(&t.index, pos),
                });
                last = Some((i + 8, out.len() - 1));
                i += 8;
            }
            0xAD => {
                let Some((after, k)) = last.take() else {
                    i += 3;
                    continue;
                };
                let same_sector = n
                    .get(i + 3)
                    .is_some_and(|&(b, _)| rt[usize::from(b)] == out[k].sector);
                if i < after
                    || i - after > MAX_ADDR_TO_DATA
                    || out[k].data.is_some()
                    || !same_sector
                {
                    i += 3;
                    continue;
                }
                let Some(f) = n.get(i + 4..i + 4 + VALUES) else {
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
                let (field, stored, computed) = decode(&w);
                let crc_ok = valid && stored == computed;
                out[k].data = Some(RawData {
                    bytes: payload(&field, stored),
                    mark: 0,
                    deleted: false,
                    crc_ok,
                    rev: rev_of(&t.index, pos),
                });
                i += if crc_ok { 4 + VALUES } else { 3 };
            }
            _ => i += 1,
        }
    }
    out
}

/// The address field values (before translation) of a sector.
pub fn address(cyl: u8, side: u8, sector: u8, format: u8) -> [u8; 5] {
    let trk = cyl & 0x3F;
    let sb = ((side & 1) << 5) | ((cyl >> 6) & 0x1F);
    [trk, sector, sb, format, trk ^ sector ^ sb ^ format]
}

/// Translate six-bit values to disk nibbles.
pub fn to_nibbles(v: &[u8]) -> Vec<u8> {
    let t = write_table();
    v.iter().map(|&x| t[usize::from(x & 0x3F)]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_layout() {
        let field: Vec<u8> = (0..FIELD as u32).map(|i| (i * 131 + 7) as u8).collect();
        let w = encode(&field);
        assert_eq!(w.len(), 703);
        assert!(w.iter().all(|&v| v < 64));
        let (d, stored, computed) = decode(&w);
        assert_eq!(d, field);
        assert_eq!(stored, computed);
        let mut bad = w.clone();
        bad[300] ^= 1;
        let (_, s, c) = decode(&bad);
        assert_ne!(s, c);
        let p = payload(&field, stored);
        assert!(verify(&p));
        let mut q = p.clone();
        q[5] ^= 0x10;
        assert!(!verify(&q));
        assert_eq!(interleave(12), [0, 6, 1, 7, 2, 8, 3, 9, 4, 10, 5, 11]);
        let mut v = interleave(11);
        v.sort_unstable();
        assert_eq!(v, (0..11).collect::<Vec<u8>>());
        assert_eq!((0..80).map(|c| u32::from(sectors_on(c))).sum::<u32>(), 800);
        assert_eq!(address(70, 0, 0, 0x22), [6, 0, 1, 0x22, 0x25]);
        assert_eq!(address(17, 1, 0, 0x22), [0x11, 0, 0x20, 0x22, 0x13]);
    }
}
