// SPDX-License-Identifier: GPL-3.0-or-later
//! RSPC: the Reed-Solomon product-like code that protects Mode 1 and Mode 2 Form 1
//! sectors.
//!
//! # Provenance
//!
//! ECMA-130 (2nd ed., 1996), Annex A:
//! - A.2: bytes 12..2352 form 1170 words S(n) = MSB[B(2n+13)] + LSB[B(2n+12)]; the
//!   code is applied twice, once to the LSB bytes and once to the MSB bytes (the two
//!   *planes* here), and a byte's number in its plane is the number of its word.
//! - A.3: words are arranged in 26 rows of 43; the 43 columns are the P-vectors,
//!   (26,24) RS codewords whose M_P-th byte is S(43 M_P + N_P); the 26 diagonals are
//!   the Q-vectors, (45,43) RS codewords whose M_Q-th byte is
//!   S((44 M_Q + 43 N_Q) mod 1118) for M_Q < 43, followed by the Q-parity words
//!   S(43*26 + N_Q) and S(44*26 + N_Q). Each vector V satisfies H V = 0 with
//!   H_P = [[1, 1, ..., 1], [a^25, a^24, ..., a, 1]] and
//!   H_Q = [[1, 1, ..., 1], [a^44, a^43, ..., a, 1]] over GF(2^8) (the private `gf`
//!   module).
//! - A.4: P-parity fills words 1032..1118 (bytes 2076..2248), Q-parity words
//!   1118..1170 (bytes 2248..2352).
//!
//! For Mode 2 Form 1 the header bytes 12..16 are taken as zero when the parity is
//! computed and checked (CD-ROM XA), so a sector's parity does not depend on its
//! address; callers zero them in a working copy.
//!
//! Decoding is the textbook decoding of a distance-3 RS code from its two syndromes
//! S0 = sum v_i and S1 = sum a^(n-1-i) v_i (Lin and Costello, *Error Control Coding*,
//! 2nd ed., chapter 7): one error of value S0 at the position with a^(n-1-i) = S1/S0,
//! or two erasures at known positions by solving the 2x2 system. Iteration between the
//! P and Q codes follows the usual product-code decoding scheme. The iteration and
//! the acceptance rule live in [`crate::repair()`].

use crate::gf::{alpha_pow, div, mul, mul_alpha, LOG};
use crate::layout::SECTOR_SIZE;

/// Length of a P codeword.
pub const P_LEN: usize = 26;
/// Number of P codewords (43 columns x 2 planes).
pub const P_COUNT: usize = 86;
/// Length of a Q codeword.
pub const Q_LEN: usize = 45;
/// Number of Q codewords (26 diagonals x 2 planes).
pub const Q_COUNT: usize = 52;
/// All codewords.
pub const CODEWORDS: usize = P_COUNT + Q_COUNT;

const fn word_pos(word: usize, plane: usize) -> u16 {
    (12 + 2 * word + plane) as u16
}

const fn build_p() -> [[u16; P_LEN]; P_COUNT] {
    let mut t = [[0u16; P_LEN]; P_COUNT];
    let mut plane = 0;
    while plane < 2 {
        let mut np = 0;
        while np < 43 {
            let mut mp = 0;
            while mp < P_LEN {
                t[plane * 43 + np][mp] = word_pos(43 * mp + np, plane);
                mp += 1;
            }
            np += 1;
        }
        plane += 1;
    }
    t
}

const fn build_q() -> [[u16; Q_LEN]; Q_COUNT] {
    let mut t = [[0u16; Q_LEN]; Q_COUNT];
    let mut plane = 0;
    while plane < 2 {
        let mut nq = 0;
        while nq < 26 {
            let mut mq = 0;
            while mq < 43 {
                t[plane * 26 + nq][mq] = word_pos((44 * mq + 43 * nq) % 1118, plane);
                mq += 1;
            }
            t[plane * 26 + nq][43] = word_pos(43 * 26 + nq, plane);
            t[plane * 26 + nq][44] = word_pos(44 * 26 + nq, plane);
            nq += 1;
        }
        plane += 1;
    }
    t
}

/// Byte positions (in the 2352-byte sector) of each P codeword, parity last.
pub const P_VECTORS: [[u16; P_LEN]; P_COUNT] = build_p();
/// Byte positions of each Q codeword, parity last.
pub const Q_VECTORS: [[u16; Q_LEN]; Q_COUNT] = build_q();

/// The P codeword and the Q codeword that contain sector byte `pos`, if any.
pub fn codewords_of(pos: usize) -> (Option<usize>, Option<usize>) {
    if !(12..SECTOR_SIZE).contains(&pos) {
        return (None, None);
    }
    let word = (pos - 12) / 2;
    let plane = (pos - 12) % 2;
    let p = (word < 1118).then(|| plane * 43 + word % 43);
    let q = if word >= 1144 {
        word - 1144
    } else if word >= 1118 {
        word - 1118
    } else {
        // Row r = word / 43, column c = word % 43 lie on diagonal (r - c) mod 26.
        (word / 43 + 26 * 2 - word % 43) % 26
    };
    (p, Some(plane * 26 + q))
}

/// The two syndromes (S0, S1) of the codeword at `positions`.
pub fn syndromes(buf: &[u8; SECTOR_SIZE], positions: &[u16]) -> (u8, u8) {
    let (mut s0, mut s1) = (0u8, 0u8);
    for &p in positions {
        let v = buf[p as usize];
        s0 ^= v;
        s1 = mul_alpha(s1) ^ v;
    }
    (s0, s1)
}

/// Writes the two parity bytes (the last two positions) so that the syndromes of the
/// codeword are zero.
fn encode_codeword(buf: &mut [u8; SECTOR_SIZE], positions: &[u16]) {
    let n = positions.len();
    let (mut a, mut b) = (0u8, 0u8);
    for &p in &positions[..n - 2] {
        let v = buf[p as usize];
        a ^= v;
        b = mul_alpha(b) ^ v;
    }
    // b = sum v_i a^(n-3-i); the second check row needs sum v_i a^(n-1-i).
    let b = mul_alpha(mul_alpha(b));
    // p0 + p1 = a and a*p0 + p1 = b  =>  p0 = (a + b) / (alpha + 1).
    let p0 = div(a ^ b, 0x03);
    buf[positions[n - 2] as usize] = p0;
    buf[positions[n - 1] as usize] = a ^ p0;
}

/// Computes P then Q parity over bytes 12..2248 of `buf` (A.3). The caller zeroes
/// the header first for Mode 2 Form 1.
pub fn encode(buf: &mut [u8; SECTOR_SIZE]) {
    for v in P_VECTORS.iter() {
        encode_codeword(buf, v);
    }
    for v in Q_VECTORS.iter() {
        encode_codeword(buf, v);
    }
}

/// Number of P and Q codewords with non-zero syndromes.
pub fn bad_codewords(buf: &[u8; SECTOR_SIZE]) -> (usize, usize) {
    let p = P_VECTORS
        .iter()
        .filter(|v| syndromes(buf, &v[..]) != (0, 0))
        .count();
    let q = Q_VECTORS
        .iter()
        .filter(|v| syndromes(buf, &v[..]) != (0, 0))
        .count();
    (p, q)
}

/// How many codewords check out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Census {
    /// Codewords with non-zero syndromes.
    pub bad: usize,
    /// Codewords with zero syndromes and at least one non-zero byte.
    pub good_nonzero: usize,
}

/// Counts failing codewords and informative (non-zero) valid ones.
pub fn census(buf: &[u8; SECTOR_SIZE]) -> Census {
    let mut c = Census {
        bad: 0,
        good_nonzero: 0,
    };
    let all = P_VECTORS
        .iter()
        .map(|v| &v[..])
        .chain(Q_VECTORS.iter().map(|v| &v[..]));
    for v in all {
        if syndromes(buf, v) != (0, 0) {
            c.bad += 1;
        } else if v.iter().any(|&p| buf[p as usize] != 0) {
            c.good_nonzero += 1;
        }
    }
    c
}

/// The index (0..n) of a single error explaining the syndromes, if there is one.
pub(crate) fn locate_single(n: usize, s0: u8, s1: u8) -> Option<usize> {
    if s0 == 0 || s1 == 0 {
        return None;
    }
    // a^(n-1-i) = S1 / S0.
    let k = (usize::from(LOG[s1 as usize]) + 255 - usize::from(LOG[s0 as usize])) % 255;
    (k < n).then(|| n - 1 - k)
}

/// The values of two erasures at indexes `i` != `j` of a length-`n` codeword.
pub(crate) fn solve_two_erasures(n: usize, i: usize, j: usize, s0: u8, s1: u8) -> (u8, u8) {
    let (ai, aj) = (alpha_pow(n - 1 - i), alpha_pow(n - 1 - j));
    // e_i a^ai + e_j a^aj = S1, e_i + e_j = S0.
    let ei = div(s1 ^ mul(aj, s0), ai ^ aj);
    (ei, s0 ^ ei)
}

/// Whether one erasure at index `i` with value S0 explains both syndromes.
pub(crate) fn single_erasure_consistent(n: usize, i: usize, s0: u8, s1: u8) -> bool {
    s0 != 0 && mul(alpha_pow(n - 1 - i), s0) == s1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_partition_the_words() {
        let mut in_p = [0u8; SECTOR_SIZE];
        let mut in_q = [0u8; SECTOR_SIZE];
        for (i, v) in P_VECTORS.iter().enumerate() {
            for &p in v {
                in_p[p as usize] += 1;
                assert_eq!(codewords_of(p as usize).0, Some(i));
            }
        }
        for (i, v) in Q_VECTORS.iter().enumerate() {
            for &p in v {
                in_q[p as usize] += 1;
                assert_eq!(codewords_of(p as usize).1, Some(i));
            }
        }
        for pos in 0..SECTOR_SIZE {
            let want_p = u8::from((12..2248).contains(&pos));
            let want_q = u8::from(pos >= 12);
            assert_eq!((in_p[pos], in_q[pos]), (want_p, want_q), "byte {pos}");
        }
        // Parity positions as in A.4: P-parity in 2076..2248, Q-parity in 2248..2352.
        assert!(P_VECTORS.iter().all(|v| v[24] >= 2076 && v[25] < 2248));
        assert!(Q_VECTORS.iter().all(|v| v[43] >= 2248 && v[44] >= 2248));
        // Spot checks against the A.3 tables: Q-vector 0 = words 0, 44, 88, ...
        assert_eq!(Q_VECTORS[0][1], word_pos(44, 0));
        assert_eq!(Q_VECTORS[0][40], word_pos(642, 0));
        assert_eq!(Q_VECTORS[24][2], word_pos(2, 0));
        assert_eq!(Q_VECTORS[26 + 25][42], word_pos(687, 1));
        assert_eq!(P_VECTORS[43 + 42][25], word_pos(1117, 1));
    }

    #[test]
    fn encode_then_decode_single_and_double() {
        let mut buf = [0u8; SECTOR_SIZE];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u32).wrapping_mul(2_654_435_761).rotate_left(7) as u8;
        }
        encode(&mut buf);
        assert_eq!(bad_codewords(&buf), (0, 0));
        for v in P_VECTORS
            .iter()
            .map(|v| &v[..])
            .chain(Q_VECTORS.iter().map(|v| &v[..]))
        {
            let n = v.len();
            for i in 0..n {
                let mut b = buf;
                b[v[i] as usize] ^= 0x5A;
                let (s0, s1) = syndromes(&b, v);
                assert_eq!(locate_single(n, s0, s1), Some(i));
                assert_eq!(s0, 0x5A);
                assert!(single_erasure_consistent(n, i, s0, s1));
                let j = (i + 7) % n;
                b[v[j] as usize] ^= 0xC3;
                let (s0, s1) = syndromes(&b, v);
                assert_eq!(solve_two_erasures(n, i, j, s0, s1), (0x5A, 0xC3));
                assert!(!single_erasure_consistent(n, i, s0, s1));
            }
        }
    }
}
