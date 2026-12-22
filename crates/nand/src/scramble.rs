// SPDX-License-Identifier: GPL-3.0-or-later
//! XOR scrambling of page data: a static per-page key, or a per-page-seeded LFSR
//! keystream; plus LFSR identification from known plaintext.
//!
//! # Provenance
//!
//! - Breeuwsma et al., "Forensic Data Recovery from Flash Memory", SSDDFJ 2007:
//!   controllers XOR page data with a pattern; pages of constant plaintext expose the
//!   pattern. (Used in [`crate::xorkey`].)
//! - Linear feedback shift registers in Galois form and their output as a linear
//!   recurrence over GF(2): S. W. Golomb, *Shift Register Sequences* (1967); Lin &
//!   Costello, section 4.
//! - Berlekamp–Massey over GF(2) for the shortest LFSR generating a sequence:
//!   J. L. Massey, "Shift-register synthesis and BCH decoding", IEEE Trans. Inf.
//!   Theory 15(1), 1969. Given 2L bits of keystream, it finds the connection
//!   polynomial of any LFSR of length L.
//!
//! The 32-bit LFSR and its seeding below are our own definitions for the synthetic
//! generator; they model no particular controller.
//!
//! # What is scrambled
//!
//! The page's user data (concatenated data spans of its chunks) is XORed with the
//! keystream before ECC encoding, so ECC protects the scrambled bytes and can be
//! decoded without knowing the key. The spare-area metadata is not scrambled in this
//! model.

use crate::layout::Geometry;
use crate::prng::mix64;

/// Default Galois feedback mask of [`Lfsr32`] (taps 32, 22, 2, 1).
pub const DEFAULT_LFSR_MASK: u32 = 0x8020_0003;

/// What seeds the LFSR of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedBy {
    /// The page's dump index: every page has its own keystream.
    AbsolutePage,
    /// The page's index within its block: the keystream repeats every block, so it can
    /// be estimated per page-in-block class with the static-key method.
    PageInBlock,
}

/// A 32-bit Galois LFSR keystream, seeded per page.
///
/// State update per output bit: `out = s & 1; s >>= 1; if out { s ^= mask }`. Each
/// byte takes 8 output bits, first bit in bit 7. The initial state is
/// `mix64(seed_base ^ key) as u32` (1 if that is 0), where `key` is chosen by `seed_by`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lfsr32 {
    /// Galois feedback mask.
    pub mask: u32,
    /// Base value mixed into every page seed.
    pub seed_base: u64,
    /// What identifies the page in its seed.
    pub seed_by: SeedBy,
}

impl Lfsr32 {
    /// The initial LFSR state for a page.
    pub fn state_for(&self, g: &Geometry, page_index: usize) -> u32 {
        let key = match self.seed_by {
            SeedBy::AbsolutePage => page_index as u64,
            SeedBy::PageInBlock => (page_index % g.pages_per_block as usize) as u64,
        };
        let s = mix64(self.seed_base ^ key) as u32;
        if s == 0 {
            1
        } else {
            s
        }
    }
}

/// `len` keystream bytes from a Galois LFSR starting in `state`.
pub fn lfsr_keystream(mask: u32, mut state: u32, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for b in out.iter_mut() {
        let mut v = 0u8;
        for _ in 0..8 {
            let bit = (state & 1) as u8;
            state >>= 1;
            if bit != 0 {
                state ^= mask;
            }
            v = (v << 1) | bit;
        }
        *b = v;
    }
    out
}

/// A page scrambler. XOR is its own inverse, so [`apply`](Scrambler::apply) both
/// scrambles and descrambles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scrambler {
    /// No scrambling.
    None,
    /// The same key for every page, repeated if shorter than the page data.
    StaticKey(Vec<u8>),
    /// A per-page LFSR keystream.
    Lfsr(Lfsr32),
}

impl Scrambler {
    /// XORs a page's user data with its keystream.
    pub fn apply(&self, g: &Geometry, page_index: usize, data: &mut [u8]) {
        match self {
            Scrambler::None => {}
            Scrambler::StaticKey(key) => {
                if key.is_empty() {
                    return;
                }
                for (d, k) in data.iter_mut().zip(key.iter().cycle()) {
                    *d ^= k;
                }
            }
            Scrambler::Lfsr(l) => {
                let ks = lfsr_keystream(l.mask, l.state_for(g, page_index), data.len());
                for (d, k) in data.iter_mut().zip(&ks) {
                    *d ^= k;
                }
            }
        }
    }
}

/// Bytes to bits, bit 7 first.
pub fn bytes_to_bits(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .flat_map(|&b| (0..8).rev().map(move |i| (b >> i) & 1))
        .collect()
}

/// Bits (bit 7 first) to bytes; a trailing partial byte is zero-padded.
pub fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    bits.chunks(8)
        .map(|c| {
            c.iter()
                .enumerate()
                .fold(0u8, |acc, (i, &b)| acc | ((b & 1) << (7 - i)))
        })
        .collect()
}

/// A linear recurrence over GF(2): `s[n] = sum_(i=1..L) c[i] s[n-i]`, i.e. an LFSR
/// with connection polynomial C(x) = 1 + c1 x + ... + cL x^L.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearRecurrence {
    /// Connection polynomial coefficients c0 (= 1) .. cL.
    pub conn: Vec<u8>,
}

impl LinearRecurrence {
    /// The LFSR length L.
    pub fn length(&self) -> usize {
        self.conn.len() - 1
    }

    /// Extends the first L bits of a sequence to `total` bits.
    ///
    /// # Panics
    /// If `seed_bits` is shorter than L.
    pub fn extend(&self, seed_bits: &[u8], total: usize) -> Vec<u8> {
        let l = self.length();
        assert!(seed_bits.len() >= l, "need {l} seed bits");
        let mut s: Vec<u8> = seed_bits[..l.min(total)].to_vec();
        while s.len() < total {
            let n = s.len();
            let bit = self.conn[1..]
                .iter()
                .enumerate()
                .fold(0u8, |acc, (i, &c)| acc ^ (c & s[n - 1 - i]));
            s.push(bit);
        }
        s
    }

    /// Whether the recurrence generates `bits` (from its L-th bit on).
    pub fn generates(&self, bits: &[u8]) -> bool {
        let l = self.length();
        bits.len() < l || self.extend(bits, bits.len()) == bits
    }
}

/// Berlekamp–Massey over GF(2): the shortest linear recurrence generating `bits`
/// (one bit per element).
pub fn berlekamp_massey_gf2(bits: &[u8]) -> LinearRecurrence {
    let n = bits.len();
    let mut c = vec![0u8; n + 1];
    let mut b = vec![0u8; n + 1];
    c[0] = 1;
    b[0] = 1;
    let mut l = 0usize;
    let mut last: isize = -1;
    for (i, &bit) in bits.iter().enumerate() {
        let mut d = bit & 1;
        for (j, &cj) in c.iter().enumerate().take(l + 1).skip(1) {
            d ^= cj & bits[i - j];
        }
        if d == 1 {
            let prev = c.clone();
            let shift = (i as isize - last) as usize;
            for (j, &bj) in b.iter().enumerate() {
                if j + shift > n {
                    break;
                }
                c[j + shift] ^= bj;
            }
            if 2 * l <= i {
                l = i + 1 - l;
                last = i as isize;
                b = prev;
            }
        }
    }
    c.truncate(l + 1);
    LinearRecurrence { conn: c }
}

/// Identifies the LFSR behind one page's keystream from that page's ciphertext and
/// known plaintext (for example a page known to be zero-filled).
///
/// Runs Berlekamp–Massey on the first `2 * max_len` keystream bits, then checks the
/// recurrence against the whole page. Returns `None` if the keystream is not generated
/// by an LFSR of length <= `max_len`. With the recurrence, the keystream of the page
/// can be regenerated from any L consecutive known bits.
pub fn recurrence_from_known_plaintext(
    cipher: &[u8],
    plain: &[u8],
    max_len: usize,
) -> Option<LinearRecurrence> {
    let ks: Vec<u8> = cipher.iter().zip(plain).map(|(c, p)| c ^ p).collect();
    let bits = bytes_to_bits(&ks);
    if bits.len() < 2 * max_len {
        return None;
    }
    let rec = berlekamp_massey_gf2(&bits[..2 * max_len]);
    (rec.length() <= max_len && rec.generates(&bits)).then_some(rec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom() -> Geometry {
        Geometry {
            chips: 1,
            dies_per_chip: 1,
            planes_per_die: 1,
            blocks_per_plane: 4,
            pages_per_block: 8,
            page_size: 512,
            spare_size: 16,
        }
    }

    #[test]
    fn scrambling_is_an_involution() {
        let g = geom();
        let data: Vec<u8> = (0..512).map(|i| (i * 7) as u8).collect();
        for s in [
            Scrambler::StaticKey(vec![1, 2, 3]),
            Scrambler::Lfsr(Lfsr32 {
                mask: DEFAULT_LFSR_MASK,
                seed_base: 5,
                seed_by: SeedBy::AbsolutePage,
            }),
        ] {
            let mut d = data.clone();
            s.apply(&g, 3, &mut d);
            assert_ne!(d, data);
            s.apply(&g, 3, &mut d);
            assert_eq!(d, data);
        }
    }

    #[test]
    fn page_in_block_seeding_repeats_per_block() {
        let g = geom();
        let l = Lfsr32 {
            mask: DEFAULT_LFSR_MASK,
            seed_base: 9,
            seed_by: SeedBy::PageInBlock,
        };
        assert_eq!(l.state_for(&g, 3), l.state_for(&g, 3 + 8));
        assert_ne!(l.state_for(&g, 3), l.state_for(&g, 4));
        let a = Lfsr32 {
            seed_by: SeedBy::AbsolutePage,
            ..l
        };
        assert_ne!(a.state_for(&g, 3), a.state_for(&g, 11));
    }

    #[test]
    fn bm_recovers_lfsr_from_zero_page() {
        let g = geom();
        let l = Lfsr32 {
            mask: DEFAULT_LFSR_MASK,
            seed_base: 77,
            seed_by: SeedBy::AbsolutePage,
        };
        let mut page = vec![0u8; 512];
        Scrambler::Lfsr(l).apply(&g, 17, &mut page);
        let rec = recurrence_from_known_plaintext(&page, &[0u8; 512], 64).unwrap();
        assert_eq!(rec.length(), 32);
        // The first 32 bits regenerate the whole page keystream.
        let bits = bytes_to_bits(&page);
        assert_eq!(bits_to_bytes(&rec.extend(&bits[..32], bits.len())), page);
        // The same recurrence describes every other page's keystream too.
        let mut other = vec![0u8; 512];
        Scrambler::Lfsr(l).apply(&g, 30, &mut other);
        assert!(rec.generates(&bytes_to_bits(&other)));
        // Random bytes are not a short LFSR sequence.
        let mut rng = crate::prng::SplitMix64::new(1);
        let mut noise = vec![0u8; 512];
        rng.fill_bytes(&mut noise);
        assert!(recurrence_from_known_plaintext(&noise, &[0u8; 512], 64).is_none());
    }

    #[test]
    fn bm_small_known_sequence() {
        // s[n] = s[n-1] ^ s[n-3] (x^3 + x^2 + 1 reciprocal): period 7.
        let s = [1u8, 0, 0, 1, 1, 1, 0, 1, 0, 0, 1, 1, 1, 0];
        let rec = berlekamp_massey_gf2(&s);
        assert_eq!(rec.length(), 3);
        assert!(rec.generates(&s));
    }
}
