// SPDX-License-Identifier: GPL-3.0-or-later
//! The CD-ROM error detection code (EDC): a 32-bit CRC.
//!
//! # Provenance
//!
//! ECMA-130 (2nd ed., 1996), clause 14.3: the check polynomial is
//! P(x) = (x^16 + x^15 + x^2 + 1)(x^16 + x^2 + x + 1)
//!      = x^32 + x^31 + x^16 + x^15 + x^4 + x^3 + x + 1,
//! "the least significant bit of a data byte is used first" and "the least significant
//! parity bit (x^0) is stored in the most significant bit position of byte 2 067".
//!
//! Feeding bits LSB first is the bit-reflected form of the CRC, so the register below
//! runs on the reflected polynomial (bit i of `0xD801_8001` = coefficient of
//! x^(31-i)) with a zero preset and no final inversion, and the 32-bit result is
//! stored little-endian: its bit 31, the x^0 coefficient, lands in bit 7 of the last
//! byte, as 14.3 requires. The test module checks this against a bit-serial
//! polynomial division written directly from the clause.
//!
//! Coverage per sector layout (see [`crate::layout`]): Mode 1 bytes 0..2064 (sync,
//! header and user data, ECMA-130 14.3); Mode 2 Form 1 bytes 16..2072 and Form 2
//! bytes 16..2348 (subheader and user data; CD-ROM XA, as tabulated for READ CD in
//! MMC-6). An all-zero Form 2 EDC field means "no EDC recorded".

/// The reflected check polynomial of ECMA-130 14.3 (x^32 implied).
pub const EDC_POLY_REFLECTED: u32 = 0xD801_8001;

const fn build_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ EDC_POLY_REFLECTED
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const TABLE: [u32; 256] = build_table();

/// Continues an EDC computation over `data`.
pub fn edc_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = (crc >> 8) ^ TABLE[((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    crc
}

/// The EDC of `data` (zero preset). Store it with `to_le_bytes`.
pub fn edc(data: &[u8]) -> u32 {
    edc_update(0, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// x^31 + x^16 + x^15 + x^4 + x^3 + x + 1: P(x) without its x^32 term.
    const POLY_NORMAL: u32 = 0x8001_801B;

    /// Bit-serial long division straight from ECMA-130 14.3: the message bits, each
    /// byte LSB first, are the coefficients of M(x) from the highest degree down;
    /// returns M(x) * x^32 mod P(x) with bit k = coefficient of x^k.
    fn reference_remainder(bytes: &[u8]) -> u32 {
        let mut reg = 0u32;
        for &b in bytes {
            for k in 0..8 {
                let bit = u32::from((b >> k) & 1);
                let top = (reg >> 31) ^ bit;
                reg <<= 1;
                if top != 0 {
                    reg ^= POLY_NORMAL;
                }
            }
        }
        reg
    }

    /// Place the 32 parity bits as 14.3 says: x^31 is sent first, bytes LSB first,
    /// so x^0 ends up in the most significant bit of the fourth byte.
    fn reference_field(rem: u32) -> [u8; 4] {
        let mut out = [0u8; 4];
        for t in 0..32 {
            let coeff = (rem >> (31 - t)) & 1;
            out[t / 8] |= (coeff as u8) << (t % 8);
        }
        out
    }

    #[test]
    fn matches_bit_serial_definition() {
        let mut data = vec![0u8; 2064];
        let mut x = 0x1234_5678u32;
        for b in data.iter_mut() {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *b = (x >> 16) as u8;
        }
        for len in [0usize, 1, 2, 3, 16, 2056, 2064] {
            let d = &data[..len];
            let field = edc(d).to_le_bytes();
            assert_eq!(field, reference_field(reference_remainder(d)), "len {len}");
            // The codeword (data followed by the EDC field) is divisible by P(x).
            let mut cw = d.to_vec();
            cw.extend_from_slice(&field);
            assert_eq!(reference_remainder(&cw), 0, "len {len}");
            assert_eq!(edc(&cw), 0);
        }
    }

    #[test]
    fn zero_data_has_zero_edc_and_update_chains() {
        // The zero polynomial has remainder zero: an all-zero region has EDC 0.
        assert_eq!(edc(&[0u8; 2332]), 0);
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        assert_eq!(edc_update(edc(&data[..300]), &data[300..]), edc(&data));
        // A single flipped bit is always detected.
        let base = edc(&data);
        for i in [0usize, 1, 500, 999] {
            let mut d = data.clone();
            d[i] ^= 0x10;
            assert_ne!(edc(&d), base);
        }
    }
}
