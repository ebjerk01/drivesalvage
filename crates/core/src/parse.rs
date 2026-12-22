// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers for the pure, safe parsers in [`crate::ata`] and [`crate::nvme`].
//!
//! Provenance: written from general knowledge of little-endian data layouts used by
//! ATA/ACS-4 (IDENTIFY DEVICE strings are byte-swapped words, ACS-4 "ATA string"
//! convention) and NVM Express Base 2.x (ASCII fields padded with spaces). No vendor
//! code, firmware or third-party tool source was consulted.

use std::fmt;

/// A buffer could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// The buffer is shorter than the structure requires.
    TooShort {
        what: &'static str,
        need: usize,
        got: usize,
    },
    /// The buffer has the right size but contradicts the standard's layout.
    Invalid { what: &'static str, detail: String },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::TooShort { what, need, got } => {
                write!(f, "{what}: buffer too short ({got} bytes, need {need})")
            }
            ParseError::Invalid { what, detail } => write!(f, "{what}: {detail}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Fail with [`ParseError::TooShort`] unless `buf` holds at least `need` bytes.
pub(crate) fn need(what: &'static str, buf: &[u8], need: usize) -> Result<(), ParseError> {
    if buf.len() < need {
        Err(ParseError::TooShort {
            what,
            need,
            got: buf.len(),
        })
    } else {
        Ok(())
    }
}

// The integer readers below return 0 for out-of-range offsets instead of panicking.
// Every parser checks the buffer length up front, so this only guards against
// programming errors; it never hides a short buffer from the caller.

pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    match b.get(o..o + 2) {
        Some(s) => u16::from_le_bytes([s[0], s[1]]),
        None => 0,
    }
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    match b.get(o..o + 4) {
        Some(s) => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    match b.get(o..o + 8) {
        Some(s) => {
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            u64::from_le_bytes(a)
        }
        None => 0,
    }
}

pub(crate) fn le128(b: &[u8], o: usize) -> u128 {
    match b.get(o..o + 16) {
        Some(s) => {
            let mut a = [0u8; 16];
            a.copy_from_slice(s);
            u128::from_le_bytes(a)
        }
        None => 0,
    }
}

/// Render raw identity bytes as text without losing information: printable ASCII is
/// kept, anything else becomes `\xNN`. Trailing spaces and NULs are trimmed, and so
/// are leading spaces (ATA strings are often right-justified).
pub(crate) fn printable(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .rposition(|&c| c != b' ' && c != 0)
        .map_or(0, |p| p + 1);
    let start = bytes[..end].iter().position(|&c| c != b' ').unwrap_or(end);
    let mut s = String::with_capacity(end - start);
    for &c in &bytes[start..end] {
        if (0x20..0x7f).contains(&c) {
            s.push(c as char);
        } else {
            s.push_str(&format!("\\x{c:02x}"));
        }
    }
    s
}

/// Decode an ATA string: `words` 16-bit words starting at word `first`, where each
/// word holds two characters with the first character in bits 15:8.
pub(crate) fn ata_string(b: &[u8], first: usize, words: usize) -> String {
    let mut raw = Vec::with_capacity(words * 2);
    for w in first..first + words {
        let v = le16(b, w * 2);
        raw.push((v >> 8) as u8);
        raw.push(v as u8);
    }
    printable(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_are_little_endian_and_bounds_safe() {
        let b = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        assert_eq!(le16(&b, 0), 0x0201);
        assert_eq!(le32(&b, 0), 0x0403_0201);
        assert_eq!(le64(&b, 8), 0x100f_0e0d_0c0b_0a09);
        assert_eq!(le128(&b, 0) >> 120, 16);
        assert_eq!(le16(&b, 15), 0);
        assert_eq!(le128(&b, 1), 0);
    }

    #[test]
    fn printable_trims_and_escapes() {
        assert_eq!(printable(b"  ABC  \0\0"), "ABC");
        assert_eq!(printable(b"A\xffB"), "A\\xffB");
        assert_eq!(printable(b"    "), "");
        assert_eq!(printable(b""), "");
    }

    #[test]
    fn ata_string_swaps_bytes_within_words() {
        // "ABCD" stored as words 0x4142, 0x4344 in little-endian order.
        let b = [0x42, 0x41, 0x44, 0x43];
        assert_eq!(ata_string(&b, 0, 2), "ABCD");
    }

    #[test]
    fn need_reports_sizes() {
        let e = need("x", &[0; 3], 4).unwrap_err();
        assert_eq!(
            e,
            ParseError::TooShort {
                what: "x",
                need: 4,
                got: 3
            }
        );
        assert!(e.to_string().contains("too short"));
    }
}
