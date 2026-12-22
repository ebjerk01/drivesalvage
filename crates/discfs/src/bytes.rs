// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounds-checked field access. Every on-disc structure is read through these
//! helpers, so a truncated or garbage descriptor yields `None`, never a panic.
//!
//! Provenance: original code. Byte orders from ECMA-119 clause 7 (7.2.1 / 7.3.1
//! little-endian, 7.2.2 / 7.3.2 big-endian, 7.2.3 / 7.3.3 both-byte orders) and
//! ECMA-167 1/7.1 (little-endian numeric values).

/// `len` bytes at `off`.
pub(crate) fn slice(b: &[u8], off: usize, len: usize) -> Option<&[u8]> {
    b.get(off..off.checked_add(len)?)
}

pub(crate) fn u8_at(b: &[u8], off: usize) -> Option<u8> {
    b.get(off).copied()
}

pub(crate) fn le16(b: &[u8], off: usize) -> Option<u16> {
    let s = slice(b, off, 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

pub(crate) fn le32(b: &[u8], off: usize) -> Option<u32> {
    let s = slice(b, off, 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = slice(b, off, 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn le64(b: &[u8], off: usize) -> Option<u64> {
    let s = slice(b, off, 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}

/// ECMA-119 7.3.3 both-byte-order 32-bit field (little-endian half first). The
/// little-endian half is used; [`both32_consistent`] tells whether the halves agree.
pub(crate) fn both32(b: &[u8], off: usize) -> Option<u32> {
    le32(b, off)
}

/// ECMA-119 7.2.3 both-byte-order 16-bit field.
pub(crate) fn both16(b: &[u8], off: usize) -> Option<u16> {
    le16(b, off)
}

/// Whether both halves of a 7.3.3 field hold the same value.
pub(crate) fn both32_consistent(b: &[u8], off: usize) -> bool {
    matches!((le32(b, off), be32(b, off + 4)), (Some(a), Some(c)) if a == c)
}

/// Round `n` up to a multiple of `m` (`m` > 0), saturating.
pub(crate) fn round_up(n: u64, m: u64) -> u64 {
    n.div_ceil(m).saturating_mul(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_bounds_is_none() {
        let b = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(le16(&b, 0), Some(0x0201));
        assert_eq!(le32(&b, 4), Some(0x0807_0605));
        assert_eq!(le32(&b, 5), None);
        assert_eq!(le64(&b, 1), None);
        assert_eq!(slice(&b, usize::MAX, 2), None);
        assert!(!both32_consistent(&b, 0));
        assert_eq!(round_up(5, 4), 8);
        assert_eq!(round_up(u64::MAX, 2048), u64::MAX);
    }
}
