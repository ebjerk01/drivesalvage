// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic synthetic sectors and damage, for tests here and in other crates.
//!
//! Valid sectors come from [`crate::build_sector`] with user data from a seeded PRNG;
//! damage is injected with known positions so that a test can tell a true repair from
//! a false one. Same seed, same sectors, on every platform.
//!
//! # Provenance
//!
//! Original code. The PRNG is SplitMix64 (G. L. Steele, D. Lea and C. H. Flood,
//! "Fast splittable pseudorandom number generators", OOPSLA 2014; constants from that
//! paper) with multiply-shift range reduction (D. Lemire, "Fast random integer
//! generation in an interval", ACM TOMACS 29(1), 2019). Not cryptographic.

use std::ops::Range;

use crate::c2::C2Map;
use crate::layout::{Mode, Msf, Subheader, SECTOR_SIZE, SUBMODE_DATA, SUBMODE_FORM2};
use crate::{build_sector, build_xa_sector};

/// SplitMix64.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// A generator from `seed`.
    pub fn new(seed: u64) -> Rng {
        Rng { state: seed }
    }

    /// The next 64 bits.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..n`. Panics if `n == 0`.
    pub fn below(&mut self, n: usize) -> usize {
        assert!(n > 0, "below(0)");
        ((u128::from(self.next_u64()) * n as u128) >> 64) as usize
    }

    /// A value in `range`. Panics if it is empty.
    pub fn in_range(&mut self, range: Range<usize>) -> usize {
        range.start + self.below(range.len())
    }

    /// A random non-zero byte (an error value that always changes the byte).
    pub fn nonzero_byte(&mut self) -> u8 {
        1 + self.below(255) as u8
    }

    /// Fills `buf` with random bytes.
    pub fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }

    /// `count` distinct values from `range`, in random order. Panics if the range is
    /// shorter than `count`.
    pub fn distinct(&mut self, range: Range<usize>, count: usize) -> Vec<usize> {
        let mut all: Vec<usize> = range.collect();
        assert!(count <= all.len(), "distinct: {count} > {}", all.len());
        for i in 0..count {
            let j = i + self.below(all.len() - i);
            all.swap(i, j);
        }
        all.truncate(count);
        all
    }
}

/// A valid sector of `mode` at `lba` with random user data (and, for Mode 2 XA, a
/// random file and channel number). Panics if `lba` has no MSF address.
pub fn random_sector(rng: &mut Rng, mode: Mode, lba: i32) -> [u8; SECTOR_SIZE] {
    let msf = Msf::from_lba(lba).expect("lba in the MSF range");
    let mut data = vec![0u8; mode.user_len()];
    rng.fill(&mut data);
    let built = match mode {
        Mode::Mode2Form1 | Mode::Mode2Form2 => {
            let sub = Subheader {
                file: rng.below(4) as u8,
                channel: rng.below(32) as u8,
                submode: if mode == Mode::Mode2Form2 {
                    SUBMODE_FORM2
                } else {
                    SUBMODE_DATA
                },
                coding: 0,
            };
            build_xa_sector(msf, sub, &data, true)
        }
        _ => build_sector(mode, msf, &data),
    };
    built.expect("user data has the mode's length")
}

/// XORs `count` distinct random bytes in `range` with non-zero values. Returns the
/// positions.
pub fn corrupt_random(
    sector: &mut [u8; SECTOR_SIZE],
    rng: &mut Rng,
    count: usize,
    range: Range<usize>,
) -> Vec<usize> {
    let pos = rng.distinct(range, count);
    for &p in &pos {
        sector[p] ^= rng.nonzero_byte();
    }
    pos
}

/// Changes every byte of `start..start + len` (clipped to the sector), as a burst
/// from a scratch or a defect would. Returns the positions.
pub fn corrupt_burst(
    sector: &mut [u8; SECTOR_SIZE],
    rng: &mut Rng,
    start: usize,
    len: usize,
) -> Vec<usize> {
    let end = start.saturating_add(len).min(SECTOR_SIZE);
    for b in &mut sector[start.min(end)..end] {
        *b ^= rng.nonzero_byte();
    }
    (start.min(end)..end).collect()
}

/// A C2 map flagging `positions`, plus `false_flags` random good bytes (drives flag
/// generously: whole CIRC frames around a defect).
pub fn c2_for(positions: &[usize], rng: &mut Rng, false_flags: usize) -> C2Map {
    let mut m = C2Map::new();
    for &p in positions {
        m.set(p);
    }
    for _ in 0..false_flags {
        m.set(rng.below(SECTOR_SIZE));
    }
    m
}

/// Damages one or two bytes of the header (12..16). Returns the positions.
pub fn damage_header(sector: &mut [u8; SECTOR_SIZE], rng: &mut Rng) -> Vec<usize> {
    let count = 1 + rng.below(2);
    corrupt_random(sector, rng, count, 12..16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_reference_and_damage() {
        // First output for seed 0 of the reference SplitMix64.
        assert_eq!(Rng::new(0).next_u64(), 0xE220_A839_7B1D_CDAF);
        let a = random_sector(&mut Rng::new(5), Mode::Mode1, 0);
        let b = random_sector(&mut Rng::new(5), Mode::Mode1, 0);
        assert_eq!(a, b);
        let mut s = a;
        let pos = corrupt_random(&mut s, &mut Rng::new(1), 10, 16..2064);
        assert_eq!(pos.len(), 10);
        assert_eq!((0..SECTOR_SIZE).filter(|&i| s[i] != a[i]).count(), 10);
        let mut s = a;
        let pos = corrupt_burst(&mut s, &mut Rng::new(2), 2340, 100);
        assert_eq!(pos, (2340..2352).collect::<Vec<_>>());
        assert!(pos.iter().all(|&p| s[p] != a[p]));
    }
}
