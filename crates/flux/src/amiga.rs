// SPDX-License-Identifier: GPL-3.0-or-later
//! AmigaDOS trackdisk MFM sectors.
//!
//! An Amiga track holds 11 (DD) or 22 (HD) sectors of 512 bytes, written
//! in one go without index alignment. Each sector: two 00 bytes, two sync
//! words `0x4489`, then MFM longwords split into odd and even bits (all
//! odd bits of a block first, `(x >> 1) & 0x55555555`, then the even
//! bits): the info longword (format FF, track = cylinder * 2 + head,
//! sector, sectors to the gap), 16 bytes of sector label, the header
//! checksum, the data checksum and the 512 data bytes. A checksum is the
//! XOR of the MFM longwords of its area, masked with 0x55555555.
//!
//! Provenance: the Amiga Hardware Reference Manual (3rd ed.), chapter
//! "Disk Controller" (MFM encoding, odd/even split, sync word 4489) and the
//! public AmigaDOS trackdisk sector layout description (ROM Kernel Manual:
//! Devices, trackdisk.device). Original code.

use crate::mfm::rev_of;
use crate::track::{BitTrack, Encoding};
use crate::vote::{RawData, RawSector};

const SYNC2: u32 = 0x4489_4489;
const M: u32 = 0x5555_5555;
/// Cells from the end of the sync words to the end of the data.
const SECTOR_CELLS: usize = (2 + 8 + 2 + 2 + 256) * 32;

/// The 32 cells at `pos` as a raw MFM longword.
fn raw_long(c: &[u8], pos: usize) -> Option<u32> {
    let s = c.get(pos..pos.checked_add(32)?)?;
    Some(s.iter().fold(0u32, |w, &b| (w << 1) | u32::from(b & 1)))
}

/// A longword from its odd-bit and even-bit MFM longwords.
fn join(odd: u32, even: u32) -> u32 {
    ((odd & M) << 1) | (even & M)
}

/// The checksum of decoded longwords (as stored on disk: odd then even
/// bits, XORed and masked).
pub fn checksum(data: &[u8]) -> u32 {
    data.chunks(4)
        .map(|w| {
            let mut b = [0u8; 4];
            b[..w.len()].copy_from_slice(w);
            let v = u32::from_be_bytes(b);
            ((v >> 1) & M) ^ (v & M)
        })
        .fold(0, |a, x| a ^ x)
}

/// Every sector in the cells. Size code 2 (512 bytes); the data bytes
/// carry the 512 data bytes followed by the stored data checksum.
pub fn scan(t: &BitTrack) -> Vec<RawSector> {
    let c = &t.cells;
    let mut out = Vec::new();
    let mut sr: u32 = 0;
    let mut i = 0usize;
    while i < c.len() {
        sr = (sr << 1) | u32::from(c[i] & 1);
        i += 1;
        if sr != SYNC2 {
            continue;
        }
        let start = i - 32;
        if i + SECTOR_CELLS > c.len() {
            break;
        }
        let p = i;
        let rl = |k: usize| raw_long(c, p + 32 * k).unwrap_or(0);
        let info = join(rl(0), rl(1));
        let mut hsum = 0u32;
        for k in 0..10 {
            hsum ^= rl(k);
        }
        hsum &= M;
        let hstored = join(rl(10), rl(11));
        let dstored = join(rl(12), rl(13));
        let format = (info >> 24) as u8;
        let track = (info >> 16) as u8;
        let sector = (info >> 8) as u8;
        let id_ok = hsum == hstored && format == 0xFF && sector < 22;
        let mut bytes = Vec::with_capacity(516);
        for k in 0..128 {
            bytes.extend_from_slice(&join(rl(14 + k), rl(14 + 128 + k)).to_be_bytes());
        }
        bytes.extend_from_slice(&dstored.to_be_bytes());
        let crc_ok = verify(&bytes);
        let rev = rev_of(&t.index, start);
        out.push(RawSector {
            encoding: Encoding::AmigaMfm,
            cyl: track / 2,
            head: track & 1,
            sector,
            size_code: 2,
            id_ok,
            data: Some(RawData {
                bytes,
                mark: 0,
                deleted: false,
                crc_ok,
                rev,
            }),
            cell_pos: start,
            rev,
        });
        if id_ok {
            i = p + SECTOR_CELLS;
            sr = 0;
        }
    }
    out
}

/// Does a data field (512 bytes and the stored checksum) check?
pub fn verify(bytes: &[u8]) -> bool {
    if bytes.len() != 516 {
        return false;
    }
    let stored = u32::from_be_bytes([bytes[512], bytes[513], bytes[514], bytes[515]]);
    checksum(&bytes[..512]) == stored
}
