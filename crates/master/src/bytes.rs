// SPDX-License-Identifier: GPL-3.0-or-later
//! Byte-level helpers: both-byte-order numbers, checksums, a stable hash.
//!
//! # Provenance
//!
//! - ECMA-119 7.2.3 / 7.3.3: 16- and 32-bit numbers recorded in both byte orders
//!   (little-endian first).
//! - ECMA-167 3/7.2.6: descriptor CRC, CRC-ITU-T (x^16 + x^12 + x^5 + 1, initial
//!   value 0); its worked example "70 6A 77" gives 3299 hex (tested below).
//! - UEFI specification 2.10, 5.3.2: the GPT header and partition array CRC32
//!   (the IEEE 802.3 CRC-32, reflected polynomial EDB88320 hex, initial value and
//!   final XOR FFFFFFFF; check value of "123456789" is CBF43926 hex).
//! - FNV-1a 64 (Fowler, Noll, Vo; public domain description at
//!   www.isthe.com/chongo/tech/comp/fnv): used only to derive stable identifiers
//!   (disk signatures, GUIDs, volume set identifiers) from the volume's own data, so
//!   output stays deterministic. Rust's `DefaultHasher` is not stable across
//!   releases and is not used.
//!
//! Original code.

/// Bytes per logical sector (ECMA-119 6.1.2 with 2048-byte blocks; UDF logical
/// block size on optical media).
pub(crate) const SECTOR: u64 = 2048;

/// Whole sectors needed for `bytes`.
pub(crate) fn sectors(bytes: u64) -> u64 {
    bytes.div_ceil(SECTOR)
}

/// ECMA-119 7.2.3: little-endian then big-endian.
pub(crate) fn both16(v: u16) -> [u8; 4] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], b[0], b[1]]
}

/// ECMA-119 7.3.3: little-endian then big-endian.
pub(crate) fn both32(v: u32) -> [u8; 8] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], l[2], l[3], b[0], b[1], b[2], b[3]]
}

/// Copy `data` into `buf` at `off`.
pub(crate) fn put(buf: &mut [u8], off: usize, data: &[u8]) {
    buf[off..off + data.len()].copy_from_slice(data);
}

pub(crate) fn put16(buf: &mut [u8], off: usize, v: u16) {
    put(buf, off, &v.to_le_bytes());
}

pub(crate) fn put32(buf: &mut [u8], off: usize, v: u32) {
    put(buf, off, &v.to_le_bytes());
}

pub(crate) fn put64(buf: &mut [u8], off: usize, v: u64) {
    put(buf, off, &v.to_le_bytes());
}

/// A sector number as the 32-bit value the on-disc structures hold. Callers
/// check the volume size first, so this cannot truncate.
pub(crate) fn u32_of(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

/// CRC-ITU-T as ECMA-167 3/7.2.6 specifies it.
pub(crate) fn crc_itu(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// IEEE 802.3 CRC-32 (UEFI GPT).
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// FNV-1a 64 over `data`, starting from the offset basis mixed with `seed`.
pub(crate) fn fnv64(seed: u64, data: &[u8]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325u64 ^ seed;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_values() {
        assert_eq!(crc_itu(&[0x70, 0x6A, 0x77]), 0x3299);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(both16(0x1234), [0x34, 0x12, 0x12, 0x34]);
        assert_eq!(both32(1), [1, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(sectors(0), 0);
        assert_eq!(sectors(2049), 2);
        assert_ne!(fnv64(0, b"a"), fnv64(1, b"a"));
    }
}
