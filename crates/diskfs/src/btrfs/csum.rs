// SPDX-License-Identifier: GPL-3.0-or-later
//! The btrfs checksum algorithms: CRC32C, xxHash64, SHA-256 and BLAKE2b-256
//! (superblock `csum_type` 0..3), over metadata blocks (everything after the
//! 32-byte checksum field) and over each data sector.
//!
//! Provenance: the algorithm numbers and "CRC32c little-endian with seed
//! -1" are from the btrfs documentation ("On-disk Format", "Checksumming").
//! xxHash64 is written from the public "xxHash fast digest algorithm"
//! specification (Yann Collet, github.com/Cyan4973/xxHash doc/xxhash_spec.md);
//! SHA-256 and BLAKE2b come from the RustCrypto `sha2` and `blake2` crates
//! (MIT OR Apache-2.0). CRC32C is the table in the ext reader.

use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use sha2::Sha256;

use crate::ext::util::crc32c;

/// A checksum algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CsumType {
    Crc32c,
    Xxhash64,
    Sha256,
    Blake2b,
}

impl CsumType {
    pub(crate) fn from_raw(v: u16) -> Option<CsumType> {
        Some(match v {
            0 => CsumType::Crc32c,
            1 => CsumType::Xxhash64,
            2 => CsumType::Sha256,
            3 => CsumType::Blake2b,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            CsumType::Crc32c => "crc32c",
            CsumType::Xxhash64 => "xxhash64",
            CsumType::Sha256 => "sha256",
            CsumType::Blake2b => "blake2b",
        }
    }

    /// Bytes of one checksum.
    pub(crate) fn size(self) -> usize {
        match self {
            CsumType::Crc32c => 4,
            CsumType::Xxhash64 => 8,
            CsumType::Sha256 | CsumType::Blake2b => 32,
        }
    }

    /// The checksum of `data` (`size()` bytes, as stored).
    pub(crate) fn compute(self, data: &[u8]) -> Vec<u8> {
        match self {
            CsumType::Crc32c => (!crc32c(!0, data)).to_le_bytes().to_vec(),
            CsumType::Xxhash64 => xxh64(data, 0).to_le_bytes().to_vec(),
            CsumType::Sha256 => Sha256::digest(data).to_vec(),
            CsumType::Blake2b => Blake2b::<U32>::digest(data).to_vec(),
        }
    }

    /// Whether `stored` (at least `size()` bytes) is the checksum of `data`.
    pub(crate) fn verify(self, data: &[u8], stored: &[u8]) -> bool {
        let c = self.compute(data);
        stored.get(..c.len()) == Some(&c[..])
    }
}

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2))
        .rotate_left(31)
        .wrapping_mul(P1)
}

fn merge(acc: u64, v: u64) -> u64 {
    (acc ^ round(0, v)).wrapping_mul(P1).wrapping_add(P4)
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

/// XXH64 of `data` with `seed`.
pub(crate) fn xxh64(data: &[u8], seed: u64) -> u64 {
    let len = data.len();
    let mut p = 0usize;
    let mut acc = if len >= 32 {
        let mut v = [
            seed.wrapping_add(P1).wrapping_add(P2),
            seed.wrapping_add(P2),
            seed,
            seed.wrapping_sub(P1),
        ];
        while p + 32 <= len {
            for (k, x) in v.iter_mut().enumerate() {
                *x = round(*x, u64_at(data, p + 8 * k));
            }
            p += 32;
        }
        let mut a = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for x in v {
            a = merge(a, x);
        }
        a
    } else {
        seed.wrapping_add(P5)
    };
    acc = acc.wrapping_add(len as u64);
    while p + 8 <= len {
        acc ^= round(0, u64_at(data, p));
        acc = acc.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        p += 8;
    }
    if p + 4 <= len {
        let lane = u32::from_le_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as u64;
        acc ^= lane.wrapping_mul(P1);
        acc = acc.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        p += 4;
    }
    while p < len {
        acc ^= (data[p] as u64).wrapping_mul(P5);
        acc = acc.rotate_left(11).wrapping_mul(P1);
        p += 1;
    }
    acc ^= acc >> 33;
    acc = acc.wrapping_mul(P2);
    acc ^= acc >> 29;
    acc = acc.wrapping_mul(P3);
    acc ^ (acc >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xxh64_reference_values() {
        // Values from the xxHash specification's test vectors / sanity checks.
        assert_eq!(xxh64(b"", 0), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxh64(b"abc", 0), 0x44BC_2CF5_AD77_0999);
    }

    #[test]
    fn crc32c_as_btrfs_stores_it() {
        assert_eq!(
            CsumType::Crc32c.compute(b"123456789"),
            0xE306_9283u32.to_le_bytes().to_vec()
        );
    }
}
