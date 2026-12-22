// SPDX-License-Identifier: GPL-3.0-or-later
//! Parsers for standard ATA data structures returned by read-only commands.
//!
//! Provenance: written from the public ATA/ATAPI Command Set standard (ACS-4, INCITS
//! 529) and, for the SMART attribute table, the de facto layout first published in
//! SFF-8035i rev. 2. Each submodule names the clauses it uses. No vendor code,
//! firmware, vendor tools or third-party tool source was consulted.
//!
//! Every parser is pure and safe: it takes a byte buffer, checks its length first and
//! never panics on short or malformed input.

pub mod devstats;
pub mod identify;
pub mod logdir;
pub mod selftest;
pub mod smart;

pub use devstats::{DeviceStatistic, DeviceStatisticsPage};
pub use identify::IdentifyDevice;
pub use logdir::LogDirectory;
pub use selftest::SelfTestLog;
pub use smart::SmartData;

/// Size of one ATA log page and of the IDENTIFY DEVICE data.
pub const SECTOR: usize = 512;

/// Sum of all bytes modulo 256. ATA structures that carry a checksum in their last
/// byte are valid when this sum is zero.
pub(crate) fn byte_sum(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |a, &x| a.wrapping_add(x))
}

/// State of a trailing ATA data-structure checksum (last byte of a 512-byte page).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Checksum {
    /// The sum of all 512 bytes is zero.
    Valid { stored: u8 },
    /// The sum is not zero; `expected` is the byte that would have made it zero.
    Invalid { stored: u8, expected: u8 },
}

impl Checksum {
    pub(crate) fn of_page(page: &[u8]) -> Checksum {
        let stored = page[SECTOR - 1];
        let rest = byte_sum(&page[..SECTOR - 1]);
        let expected = 0u8.wrapping_sub(rest);
        if stored == expected {
            Checksum::Valid { stored }
        } else {
            Checksum::Invalid { stored, expected }
        }
    }

    pub fn is_valid(self) -> bool {
        matches!(self, Checksum::Valid { .. })
    }
}

/// Hand-built buffers for tests, laid out from the standards' field tables.
#[cfg(test)]
pub(crate) mod testbuf {
    /// Store a 16-bit word at word index `w` (little-endian, as returned by the device).
    pub fn put_word(b: &mut [u8], w: usize, v: u16) {
        b[w * 2..w * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }

    /// Store an ATA string at word `first`, padded with spaces to `words` words.
    pub fn put_ata_string(b: &mut [u8], first: usize, words: usize, s: &str) {
        let mut chars: Vec<u8> = s.bytes().collect();
        chars.resize(words * 2, b' ');
        for i in 0..words {
            let v = (u16::from(chars[2 * i]) << 8) | u16::from(chars[2 * i + 1]);
            put_word(b, first + i, v);
        }
    }

    /// Make the last byte the two's-complement checksum of the first 511.
    pub fn seal(b: &mut [u8]) {
        b[511] = 0;
        let s = super::byte_sum(&b[..511]);
        b[511] = 0u8.wrapping_sub(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_valid_and_invalid() {
        let mut p = [7u8; 512];
        testbuf::seal(&mut p);
        assert!(Checksum::of_page(&p).is_valid());
        p[0] ^= 1;
        assert!(!Checksum::of_page(&p).is_valid());
    }
}
