// SPDX-License-Identifier: GPL-3.0-or-later
//! The CD-ROM sector scrambler.
//!
//! # Provenance
//!
//! ECMA-130 (2nd ed., 1996), clause 15 and Annex B: bytes 12 to 2351 of a sector are
//! added modulo 2, bit by bit (least significant bit of each byte first), to the output
//! of a 15-bit maximum-length shift register fed back according to x^15 + x + 1 and
//! preset to 0000 0000 0000 0001 (the ONE being the least significant bit) after the
//! sync. The sync (bytes 0..12) is not scrambled.
//!
//! Scrambling is an XOR with a fixed sequence, so it is its own inverse; drives that
//! return scrambled sectors (for example raw reads of a data track read as audio)
//! are undone with [`descramble`].

use crate::layout::{SECTOR_SIZE, SYNC_LEN};

/// Number of scrambled bytes per sector (12..2352).
pub const SCRAMBLED_LEN: usize = SECTOR_SIZE - SYNC_LEN;

const fn build_sequence() -> [u8; SCRAMBLED_LEN] {
    let mut out = [0u8; SCRAMBLED_LEN];
    let mut reg: u16 = 1;
    let mut i = 0;
    while i < SCRAMBLED_LEN {
        let mut byte = 0u8;
        let mut k = 0;
        while k < 8 {
            // Output: the register's least significant bit.
            byte |= ((reg & 1) as u8) << k;
            // x^15 + x + 1: the new bit 14 is bit 0 XOR bit 1.
            let fb = (reg ^ (reg >> 1)) & 1;
            reg = (reg >> 1) | (fb << 14);
            k += 1;
        }
        out[i] = byte;
        i += 1;
    }
    out
}

/// The scrambling sequence for bytes 12..2352.
pub const SEQUENCE: [u8; SCRAMBLED_LEN] = build_sequence();

/// Scrambles a sector in place (ECMA-130 Annex B).
pub fn scramble(sector: &mut [u8; SECTOR_SIZE]) {
    for (b, k) in sector[SYNC_LEN..].iter_mut().zip(SEQUENCE.iter()) {
        *b ^= k;
    }
}

/// Undoes [`scramble`]; the same operation.
pub fn descramble(sector: &mut [u8; SECTOR_SIZE]) {
    scramble(sector);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_bytes_follow_from_the_preset() {
        // Preset 1: the first output bit is 1, then the ONE travels from bit 14 down
        // to bit 0 in 14 steps while the feedback stays 0, so bit 15 of the stream (bit
        // 7 of byte 1) is the next ONE: bytes 0x01, 0x80.
        assert_eq!(SEQUENCE[0], 0x01);
        assert_eq!(SEQUENCE[1], 0x80);
    }

    #[test]
    fn sequence_has_maximum_length_period() {
        // Regenerate as a bit stream and check the period is 2^15 - 1 = 32767 bits:
        // the stream must not repeat with any proper divisor of 32767 (7 * 31 * 151).
        let mut reg: u16 = 1;
        let mut bits = Vec::with_capacity(70_000);
        for _ in 0..70_000 {
            bits.push(reg & 1);
            let fb = (reg ^ (reg >> 1)) & 1;
            reg = (reg >> 1) | (fb << 14);
        }
        assert!((0..30_000).all(|i| bits[i] == bits[i + 32_767]));
        for d in [7usize, 31, 151, 217, 1057, 4681] {
            assert!((0..30_000).any(|i| bits[i] != bits[i + d]), "period {d}");
        }
        for (i, byte) in SEQUENCE.iter().enumerate() {
            let expect = (0..8).fold(0u8, |acc, k| acc | ((bits[i * 8 + k] as u8) << k));
            assert_eq!(*byte, expect);
        }
    }

    #[test]
    fn scramble_is_an_involution_and_keeps_sync() {
        let mut s = [0u8; SECTOR_SIZE];
        for (i, b) in s.iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        let orig = s;
        scramble(&mut s);
        assert_eq!(s[..SYNC_LEN], orig[..SYNC_LEN]);
        assert_ne!(s, orig);
        descramble(&mut s);
        assert_eq!(s, orig);
    }
}
