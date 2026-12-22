// SPDX-License-Identifier: GPL-3.0-or-later
//! Subchannel layouts, the Q-channel CRC, and generated P and Q.
//!
//! # Provenance
//!
//! - Subcode channels P to W: ECMA-130 (2nd ed.) clause 22: each of the 98 frames of
//!   a sector carries one subcode symbol whose bits are P (MSB) to W (LSB); the
//!   first two symbols are the S0/S1 sync, leaving 96 symbols, so 96 bits per
//!   channel per sector (12 bytes).
//! - The two 96-byte layouts: "raw" interleaved P-W, one symbol per byte with P in
//!   bit 7 (MMC-6 READ CD, sub-channel selection field: raw P-W), and the
//!   de-interleaved layout the CloneCD .sub file uses (12 bytes of P, then 12 of Q,
//!   R, S, T, U, V and W, as community descriptions of the format state).
//! - Q channel, mode 1 (ADR 1) in the program area, ECMA-130 22.3.3: CONTROL (4
//!   bits) and ADR (4 bits), TNO, INDEX, MIN, SEC, FRAME (running time within the
//!   track), ZERO, AMIN, ASEC, AFRAME (absolute time), all BCD, then a 16-bit CRC.
//!   The CRC (ECMA-130 22.3.3.6, the Red Book CRC) has generator polynomial
//!   x^16 + x^12 + x^5 + 1 over the 80 preceding bits, and the parity bits are
//!   recorded inverted; MSB first. In the catalogue of parametrised CRCs (Greg
//!   Cook, "CRC RevEng catalogue") this is CRC-16/GSM: poly 0x1021, init 0, no
//!   reflection, xorout 0xFFFF, check value 0xCE3C.
//! - During a pause (index 00) the running time counts down and ends at zero at
//!   the end of the pause (ECMA-130 22.3.3.3); the P channel is set during the
//!   pause (ECMA-130 22.2, the P channel flags the start of a track).
//!
//! Generated Q holds only the mode 1 position (no mode 2 catalog or mode 3 ISRC
//! frames); it is always reported as generated, never presented as read from a
//! disc. Original code.

use crate::layout::DiscLayout;
use crate::msf::bcd;

/// Bytes of subchannel per sector.
pub const SUB_LEN: usize = 96;
/// Bytes per channel per sector.
pub const CHANNEL_LEN: usize = 12;
/// Bytes of a Q frame (with its CRC).
pub const Q_LEN: usize = 12;

const fn build_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 {
                (c << 1) ^ 0x1021
            } else {
                c << 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const TABLE: [u16; 256] = build_table();

/// The Q-channel CRC of `data` (normally the first 10 bytes of a Q frame), as
/// recorded: the remainder of x^16+x^12+x^5+1, inverted.
pub fn crc16(data: &[u8]) -> u16 {
    let mut c: u16 = 0;
    for &b in data {
        c = (c << 8) ^ TABLE[((c >> 8) as u8 ^ b) as usize];
    }
    !c
}

/// Whether the CRC of a Q frame matches its content.
pub fn q_crc_ok(q: &[u8; Q_LEN]) -> bool {
    crc16(&q[..10]) == u16::from_be_bytes([q[10], q[11]])
}

/// A Q frame from 10 bytes, with its CRC appended.
pub fn with_crc(body: [u8; 10]) -> [u8; Q_LEN] {
    let mut q = [0u8; Q_LEN];
    q[..10].copy_from_slice(&body);
    q[10..].copy_from_slice(&crc16(&body).to_be_bytes());
    q
}

/// A mode 1 (position) Q frame: CONTROL, track and index numbers, the running time
/// `rel` within the track (frames) and the absolute LBA.
pub fn position_q(control: u8, track: u8, index: u8, rel: u32, lba: i64) -> [u8; Q_LEN] {
    let (rm, rs, rf) = crate::msf::split(rel);
    let abs = (lba + crate::msf::LBA_OFFSET).max(0) as u32;
    let (am, as_, af) = crate::msf::split(abs);
    with_crc([
        (control << 4) | 0x01,
        bcd(track as u32),
        bcd(index as u32),
        bcd(rm),
        bcd(rs),
        bcd(rf),
        0,
        bcd(am),
        bcd(as_),
        bcd(af),
    ])
}

/// The Q frame of a de-interleaved 96-byte subchannel block.
pub fn q_of(sub: &[u8; SUB_LEN]) -> [u8; Q_LEN] {
    let mut q = [0u8; Q_LEN];
    q.copy_from_slice(&sub[CHANNEL_LEN..2 * CHANNEL_LEN]);
    q
}

/// Raw interleaved P-W (one symbol per byte, P in bit 7) to the de-interleaved
/// layout (12 bytes per channel, P first).
pub fn deinterleave(raw: &[u8; SUB_LEN]) -> [u8; SUB_LEN] {
    let mut out = [0u8; SUB_LEN];
    for (i, &sym) in raw.iter().enumerate() {
        for ch in 0..8 {
            if sym & (0x80 >> ch) != 0 {
                out[ch * CHANNEL_LEN + i / 8] |= 0x80 >> (i % 8);
            }
        }
    }
    out
}

/// The de-interleaved subchannel of a 16-byte P-Q block (DiscJuggler): bytes 0..12
/// are the Q frame with its CRC, bit 7 of byte 15 the P flag. R-W are not stored
/// in this layout and come out zero.
pub fn from_pq16(pq: &[u8]) -> [u8; SUB_LEN] {
    let mut out = [0u8; SUB_LEN];
    if pq.len() >= 16 {
        out[CHANNEL_LEN..2 * CHANNEL_LEN].copy_from_slice(&pq[..Q_LEN]);
        if pq[15] & 0x80 != 0 {
            out[..CHANNEL_LEN].fill(0xFF);
        }
    }
    out
}

/// The inverse of [`deinterleave`].
pub fn interleave(de: &[u8; SUB_LEN]) -> [u8; SUB_LEN] {
    let mut out = [0u8; SUB_LEN];
    for (i, sym) in out.iter_mut().enumerate() {
        for ch in 0..8 {
            if de[ch * CHANNEL_LEN + i / 8] & (0x80 >> (i % 8)) != 0 {
                *sym |= 0x80 >> ch;
            }
        }
    }
    out
}

/// Generated de-interleaved subchannel for `lba`: P set during index 00, Q a
/// mode 1 position frame, R-W zero. `None` outside every track (lead-in and
/// lead-out areas between sessions).
pub fn generate(layout: &DiscLayout, lba: i64) -> Option<[u8; SUB_LEN]> {
    let t = &layout.tracks[layout.track_at(lba)?];
    let index = t.index_at(lba);
    let start = t.start();
    let rel = if lba < start {
        (start - 1 - lba) as u32
    } else {
        (lba - start) as u32
    };
    let mut sub = [0u8; SUB_LEN];
    if index == 0 {
        sub[..CHANNEL_LEN].fill(0xFF);
    }
    let q = position_q(t.flags.control(t.mode), t.number, index, rel, lba);
    sub[CHANNEL_LEN..2 * CHANNEL_LEN].copy_from_slice(&q);
    Some(sub)
}

/// The absolute LBA of a mode 1 Q frame, if its ADR is 1 and its time is BCD.
pub fn q_absolute_lba(q: &[u8; Q_LEN]) -> Option<i64> {
    if q[0] & 0x0F != 1 {
        return None;
    }
    let m = crate::msf::from_bcd(q[7])?;
    let s = crate::msf::from_bcd(q[8])?;
    let f = crate::msf::from_bcd(q[9])?;
    Some(crate::layout::msf_to_lba(m, s, f))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bit-serial division straight from the definition: the 80 message bits MSB
    /// first, times x^16, modulo x^16 + x^12 + x^5 + 1; the remainder inverted.
    fn reference(data: &[u8]) -> u16 {
        let mut bits: Vec<u8> = Vec::new();
        for &b in data {
            for k in (0..8).rev() {
                bits.push((b >> k) & 1);
            }
        }
        bits.extend([0u8; 16]);
        // Long division over GF(2); generator coefficients x^16..x^0.
        let mut gen = [0u8; 17];
        for p in [16, 12, 5, 0] {
            gen[16 - p] = 1;
        }
        for i in 0..bits.len() - 16 {
            if bits[i] == 1 {
                for (k, g) in gen.iter().enumerate() {
                    bits[i + k] ^= g;
                }
            }
        }
        let rem = bits[bits.len() - 16..]
            .iter()
            .fold(0u16, |acc, &b| (acc << 1) | b as u16);
        !rem
    }

    #[test]
    fn crc_known_answers() {
        // CRC-16/GSM check value from the CRC RevEng catalogue.
        assert_eq!(crc16(b"123456789"), 0xCE3C);
        assert_eq!(reference(b"123456789"), 0xCE3C);
        // All-zero Q content: remainder zero, recorded inverted.
        assert_eq!(crc16(&[0u8; 10]), 0xFFFF);
        // Table form agrees with the bit-serial definition.
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..200 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut b = [0u8; 10];
            b[..8].copy_from_slice(&x.to_le_bytes());
            b[8] = (x >> 3) as u8;
            b[9] = (x >> 11) as u8;
            assert_eq!(crc16(&b), reference(&b));
        }
    }

    #[test]
    fn position_frame_layout() {
        // Track 1, index 1, at LBA 0: abs 00:02:00, rel 00:00:00, data track.
        let q = position_q(0x4, 1, 1, 0, 0);
        assert_eq!(&q[..10], &[0x41, 0x01, 0x01, 0, 0, 0, 0, 0x00, 0x02, 0x00]);
        assert!(q_crc_ok(&q));
        assert_eq!(q_absolute_lba(&q), Some(0));
        // Track 12, index 0, two seconds before its start at LBA 4500+150.
        let q = position_q(0x0, 12, 0, 149, 4500);
        assert_eq!(
            &q[..10],
            &[0x01, 0x12, 0x00, 0, 0x01, 0x74, 0, 0x01, 0x02, 0x00]
        );
        let mut bad = q;
        bad[3] ^= 1;
        assert!(!q_crc_ok(&bad));
    }

    #[test]
    fn interleave_round_trip() {
        let mut de = [0u8; SUB_LEN];
        for (i, b) in de.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37) ^ 0x5A;
        }
        assert_eq!(deinterleave(&interleave(&de)), de);
        // P all set: bit 7 of every raw symbol.
        let mut p = [0u8; SUB_LEN];
        p[..CHANNEL_LEN].fill(0xFF);
        assert!(interleave(&p).iter().all(|&s| s == 0x80));
    }
}
