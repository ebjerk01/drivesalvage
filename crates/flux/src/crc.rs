// SPDX-License-Identifier: GPL-3.0-or-later
//! CRC-16 of IBM floppy ID and data fields.
//!
//! Provenance: ECMA-70 / ECMA-125 (and ECMA-59 for FM) define the field
//! check as the CCITT polynomial x^16 + x^12 + x^5 + 1, preset to all ones,
//! computed over the address mark and the field, most significant bit
//! first; the result is recorded high byte first, so the CRC over the
//! field and its check bytes is zero. Teledisk's header CRC uses the same
//! shift register with polynomial 0xA097 and preset 0 (Teledisk notes).
//! Original table-free code.

/// CRC-16 with polynomial `poly`, MSB first, from `init`.
pub fn crc16_poly(poly: u16, init: u16, data: &[u8]) -> u16 {
    let mut crc = init;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ poly
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-16/CCITT (polynomial 0x1021) continuing from `init`.
pub fn crc16(init: u16, data: &[u8]) -> u16 {
    crc16_poly(0x1021, init, data)
}

/// The CRC of an MFM field: preset all ones, over the three A1 sync bytes,
/// the mark and the field.
pub fn mfm_field(mark: u8, field: &[u8]) -> u16 {
    let c = crc16(0xFFFF, &[0xA1, 0xA1, 0xA1, mark]);
    crc16(c, field)
}

/// The CRC of an FM field: preset all ones, over the mark and the field.
pub fn fm_field(mark: u8, field: &[u8]) -> u16 {
    let c = crc16(0xFFFF, &[mark]);
    crc16(c, field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_value() {
        // CRC-16/CCITT-FALSE catalogue check value over "123456789".
        assert_eq!(crc16(0xFFFF, b"123456789"), 0x29B1);
        // A field followed by its CRC (high byte first) checks to zero.
        let f = [1u8, 0, 3, 2];
        let c = mfm_field(0xFE, &f);
        let mut g = f.to_vec();
        g.extend_from_slice(&c.to_be_bytes());
        assert_eq!(mfm_field(0xFE, &g), 0);
    }
}
