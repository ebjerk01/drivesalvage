// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounds-checked field readers (out-of-range reads give 0 / empty).
//!
//! Provenance: original code.

pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    b.get(o..o.saturating_add(2))
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o.saturating_add(4))
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o.saturating_add(8)).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    b.get(o..o.saturating_add(4))
        .map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn be64(b: &[u8], o: usize) -> u64 {
    b.get(o..o.saturating_add(8)).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_be_bytes(a)
    })
}

/// A NUL-padded ASCII/UTF-8 field as text (lossy, up to the first NUL).
pub(crate) fn cstr(b: &[u8], o: usize, len: usize) -> String {
    let s = b.get(o..o.saturating_add(len).min(b.len())).unwrap_or(&[]);
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).into_owned()
}

/// Lower-case hex.
pub(crate) fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// `x` rounded up to a multiple of `a` (a > 0), saturating.
pub(crate) fn align_up(x: u64, a: u64) -> u64 {
    if a == 0 {
        return x;
    }
    x.div_ceil(a).saturating_mul(a)
}
