// SPDX-License-Identifier: GPL-3.0-or-later
//! Binary BCH codes over GF(2^m): systematic encoding and bounded-distance decoding.
//!
//! # Provenance
//!
//! - S. Lin and D. J. Costello, *Error Control Coding* (2nd ed.), sections 6.1–6.3:
//!   the generator polynomial as the least common multiple of the minimal polynomials of
//!   alpha, alpha^3, ..., alpha^(2t-1) (via cyclotomic cosets); systematic encoding by
//!   division by g(x); syndromes S_j = r(alpha^j), with S_2j = S_j^2 for binary codes;
//!   Chien search for the roots of the error-locator polynomial.
//! - J. L. Massey, "Shift-register synthesis and BCH decoding", IEEE Trans. Inf.
//!   Theory 15(1), 1969: the Berlekamp–Massey iteration used for the error locator.
//! - Shortened codes (Lin & Costello, section 6.3 and 4.5): the k message bits are the
//!   top coefficients of a codeword of length k + r < 2^m - 1; the leading positions are
//!   implicitly zero, so the Chien search only visits the k + r real positions.
//! - Byte-at-a-time division with a 256-entry remainder table is the standard
//!   table-driven CRC technique (e.g. D. V. Sarwate, "Computation of cyclic redundancy
//!   checks via table look-up", CACM 31(8), 1988).
//!
//! # Bit and byte conventions
//!
//! A codeword is a serial bit string b_0 .. b_(n-1): first the k message bits, then the
//! r parity bits. As a polynomial, c(x) = sum of b_i x^(n-1-i), so the first message bit
//! is the highest-degree coefficient. [`BitOrder`] says how the serial bits are packed
//! into bytes, for the message and the parity alike. Parity occupies
//! `ceil(r / 8)` bytes; the unused low-order serial positions of the last byte are
//! written as 0 and ignored on decoding.

use crate::gf::Gf;
use crate::{Error, Result};

/// How serial code bits are packed into bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BitOrder {
    /// Bit 7 of each byte is the first serial bit.
    #[default]
    MsbFirst,
    /// Bit 0 of each byte is the first serial bit.
    LsbFirst,
}

impl BitOrder {
    /// Maps a stored byte to its serial bits (first serial bit as bit 7), and back: the
    /// map is its own inverse.
    #[inline]
    pub fn serial(self, b: u8) -> u8 {
        match self {
            BitOrder::MsbFirst => b,
            BitOrder::LsbFirst => b.reverse_bits(),
        }
    }

    /// The mask of serial bit `i` (counted from the start of a byte string) within its
    /// byte `i / 8`.
    #[inline]
    pub fn mask(self, i: usize) -> u8 {
        match self {
            BitOrder::MsbFirst => 0x80 >> (i % 8),
            BitOrder::LsbFirst => 1 << (i % 8),
        }
    }
}

/// Parameters of a binary BCH code (the message length is chosen per chunk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BchParams {
    /// Field degree: the code lives in GF(2^m), 2 <= m <= 16.
    pub m: u32,
    /// Designed error-correction capability in bits.
    pub t: u32,
    /// Primitive polynomial (bit i = coefficient of x^i); `None` for the default.
    pub prim_poly: Option<u32>,
    /// Bit packing of message and parity.
    pub bit_order: BitOrder,
}

impl BchParams {
    /// A code with the default primitive polynomial and MSB-first packing.
    pub fn new(m: u32, t: u32) -> Self {
        BchParams {
            m,
            t,
            prim_poly: None,
            bit_order: BitOrder::MsbFirst,
        }
    }
}

/// Number of parity bits r = deg g(x) for a binary BCH code with parameters (m, t),
/// without building the field. r <= m * t.
pub fn parity_bits(m: u32, t: u32) -> Result<usize> {
    if !(2..=16).contains(&m) {
        return Err(Error::InvalidEcc(format!(
            "field degree m={m} not in 2..=16"
        )));
    }
    let n = (1usize << m) - 1;
    let t = t as usize;
    if t == 0 || 2 * t >= n {
        return Err(Error::InvalidEcc(format!(
            "t={t} out of range for m={m} (need 1 <= t and 2t < {n})"
        )));
    }
    let mut covered = vec![false; n];
    let mut r = 0;
    for i in (1..2 * t).step_by(2) {
        if covered[i] {
            continue;
        }
        let mut j = i;
        loop {
            covered[j] = true;
            r += 1;
            j = (2 * j) % n;
            if j == i {
                break;
            }
        }
    }
    if r >= n {
        return Err(Error::InvalidEcc(format!(
            "t={t} leaves no message bits for m={m}"
        )));
    }
    Ok(r)
}

/// Parity bytes for (m, t): `ceil(parity_bits / 8)`.
pub fn parity_bytes(m: u32, t: u32) -> Result<usize> {
    Ok(parity_bits(m, t)?.div_ceil(8))
}

/// The generator polynomial g(x) over GF(2), one coefficient (0 or 1) per degree.
pub fn generator_polynomial(gf: &Gf, t: usize) -> Vec<u8> {
    let n = gf.order() as usize;
    let mut covered = vec![false; n];
    let mut g = vec![1u8];
    for i in (1..2 * t).step_by(2) {
        if covered[i] {
            continue;
        }
        // Minimal polynomial of alpha^i: product of (x + alpha^j) over its cyclotomic coset.
        let mut mp: Vec<u16> = vec![1];
        let mut j = i;
        loop {
            covered[j] = true;
            let a = gf.exp_raw(j);
            let mut next = vec![0u16; mp.len() + 1];
            for (d, &c) in mp.iter().enumerate() {
                next[d + 1] ^= c;
                next[d] ^= gf.mul(c, a);
            }
            mp = next;
            j = (2 * j) % n;
            if j == i {
                break;
            }
        }
        let mut prod = vec![0u8; g.len() + mp.len() - 1];
        for (dm, &cm) in mp.iter().enumerate() {
            assert!(cm <= 1, "minimal polynomial has a non-binary coefficient");
            if cm == 1 {
                for (dg, &cg) in g.iter().enumerate() {
                    prod[dm + dg] ^= cg;
                }
            }
        }
        g = prod;
    }
    g
}

/// The decoder found more errors than it can correct (or the received word is not
/// within distance t of any codeword). The input is left unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uncorrectable;

/// A binary BCH code, possibly shortened, for a fixed message length.
#[derive(Debug, Clone)]
pub struct BchCode {
    gf: Gf,
    t: usize,
    k_bits: usize,
    r_bits: usize,
    n_bits: usize,
    r_bytes: usize,
    bit_order: BitOrder,
    generator: Vec<u8>,
    /// g(x) without its leading term, left-aligned: aligned bit q (bit 7 of byte 0 is
    /// q = 0) is the coefficient of x^(r-1-q).
    gen_aligned: Vec<u8>,
    /// Remainder of v(x) x^r mod g(x) for each byte v, left-aligned (only if r >= 8).
    table: Vec<u8>,
    /// Mask of the real (non-pad) bits of the last aligned parity byte.
    pad_mask: u8,
}

fn xor_into(a: &mut [u8], b: &[u8]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x ^= y;
    }
}

fn shl1(reg: &mut [u8]) {
    let mut carry = 0;
    for b in reg.iter_mut().rev() {
        let next = *b >> 7;
        *b = (*b << 1) | carry;
        carry = next;
    }
}

fn feed_bit(reg: &mut [u8], gen_aligned: &[u8], bit: u8) {
    let fb = (reg[0] >> 7) ^ (bit & 1);
    shl1(reg);
    if fb != 0 {
        xor_into(reg, gen_aligned);
    }
}

impl BchCode {
    /// Builds the code for messages of `k_bits` bits. Fails if the parameters are out of
    /// range or `k_bits + r` exceeds 2^m - 1.
    pub fn new(params: &BchParams, k_bits: usize) -> Result<BchCode> {
        let gf = Gf::new(params.m, params.prim_poly)?;
        let n_full = gf.order() as usize;
        let t = params.t as usize;
        if t == 0 || 2 * t >= n_full {
            return Err(Error::InvalidEcc(format!(
                "t={t} out of range for m={}",
                params.m
            )));
        }
        let generator = generator_polynomial(&gf, t);
        let r_bits = generator.len() - 1;
        if k_bits == 0 || k_bits + r_bits > n_full {
            return Err(Error::InvalidEcc(format!(
                "{k_bits} message bits + {r_bits} parity bits exceed the code length {n_full} (m={})",
                params.m
            )));
        }
        let r_bytes = r_bits.div_ceil(8);
        let mut gen_aligned = vec![0u8; r_bytes];
        for q in 0..r_bits {
            if generator[r_bits - 1 - q] == 1 {
                gen_aligned[q / 8] |= 0x80 >> (q % 8);
            }
        }
        let used = r_bits - 8 * (r_bytes - 1);
        let pad_mask = 0xFFu8 << (8 - used);
        let mut table = Vec::new();
        if r_bits >= 8 {
            table = vec![0u8; 256 * r_bytes];
            for (v, entry) in table.chunks_exact_mut(r_bytes).enumerate() {
                for bit in (0..8).rev() {
                    feed_bit(entry, &gen_aligned, ((v >> bit) & 1) as u8);
                }
            }
        }
        Ok(BchCode {
            gf,
            t,
            k_bits,
            r_bits,
            n_bits: k_bits + r_bits,
            r_bytes,
            bit_order: params.bit_order,
            generator,
            gen_aligned,
            table,
            pad_mask,
        })
    }

    /// Field degree m.
    pub fn m(&self) -> u32 {
        self.gf.m()
    }

    /// Correction capability t in bits.
    pub fn t(&self) -> usize {
        self.t
    }

    /// Message length k in bits.
    pub fn message_bits(&self) -> usize {
        self.k_bits
    }

    /// Parity length r = deg g(x) in bits.
    pub fn parity_bits(&self) -> usize {
        self.r_bits
    }

    /// Parity length in bytes, ceil(r / 8).
    pub fn parity_bytes(&self) -> usize {
        self.r_bytes
    }

    /// Shortened codeword length n = k + r in bits.
    pub fn codeword_bits(&self) -> usize {
        self.n_bits
    }

    /// Bit packing in use.
    pub fn bit_order(&self) -> BitOrder {
        self.bit_order
    }

    /// Generator polynomial coefficients, index = degree.
    pub fn generator(&self) -> &[u8] {
        &self.generator
    }

    #[inline]
    fn feed_byte(&self, reg: &mut [u8], serial: u8) {
        if self.r_bits >= 8 {
            let idx = (reg[0] ^ serial) as usize;
            reg.copy_within(1.., 0);
            reg[self.r_bytes - 1] = 0;
            xor_into(
                reg,
                &self.table[idx * self.r_bytes..(idx + 1) * self.r_bytes],
            );
        } else {
            for bit in (0..8).rev() {
                feed_bit(reg, &self.gen_aligned, (serial >> bit) & 1);
            }
        }
    }

    fn remainder(&self, msg: &[u8]) -> Vec<u8> {
        let mut reg = vec![0u8; self.r_bytes];
        for &b in msg {
            self.feed_byte(&mut reg, self.bit_order.serial(b));
        }
        reg
    }

    fn check_byte_api(&self, msg_len: usize, parity_len: usize) {
        assert!(
            self.k_bits.is_multiple_of(8) && msg_len * 8 == self.k_bits,
            "message is {msg_len} bytes, code expects {} bits",
            self.k_bits
        );
        assert_eq!(parity_len, self.r_bytes, "parity buffer length");
    }

    /// Computes the parity of a whole-byte message into `parity`
    /// ([`parity_bytes`](Self::parity_bytes) long).
    ///
    /// # Panics
    /// If the buffer lengths do not match the code.
    pub fn encode_into(&self, msg: &[u8], parity: &mut [u8]) {
        self.check_byte_api(msg.len(), parity.len());
        let reg = self.remainder(msg);
        for (p, r) in parity.iter_mut().zip(&reg) {
            *p = self.bit_order.serial(*r);
        }
    }

    /// The parity bytes of a whole-byte message.
    pub fn encode(&self, msg: &[u8]) -> Vec<u8> {
        let mut parity = vec![0u8; self.r_bytes];
        self.encode_into(msg, &mut parity);
        parity
    }

    fn xor_stored_parity(&self, reg: &mut [u8], parity: &[u8]) {
        let last = self.r_bytes - 1;
        for (i, (x, p)) in reg.iter_mut().zip(parity).enumerate() {
            let mut a = self.bit_order.serial(*p);
            if i == last {
                a &= self.pad_mask;
            }
            *x ^= a;
        }
    }

    fn flip_bytes(&self, msg: &mut [u8], parity: &mut [u8], pos: usize) {
        if pos < self.k_bits {
            msg[pos / 8] ^= self.bit_order.mask(pos);
        } else {
            let q = pos - self.k_bits;
            parity[q / 8] ^= self.bit_order.mask(q);
        }
    }

    /// Checks a whole-byte message and its parity and corrects them in place. Returns
    /// the number of corrected bits (0 for a clean chunk), or [`Uncorrectable`] with
    /// both buffers unchanged. Errors in the pad bits of the last parity byte are not
    /// code errors and are ignored.
    ///
    /// # Panics
    /// If the buffer lengths do not match the code.
    pub fn decode(
        &self,
        msg: &mut [u8],
        parity: &mut [u8],
    ) -> std::result::Result<usize, Uncorrectable> {
        self.check_byte_api(msg.len(), parity.len());
        let mut s = self.remainder(msg);
        self.xor_stored_parity(&mut s, parity);
        if s.iter().all(|&b| b == 0) {
            return Ok(0);
        }
        let positions = self.locate(&s)?;
        for &p in &positions {
            self.flip_bytes(msg, parity, p);
        }
        let mut v = self.remainder(msg);
        self.xor_stored_parity(&mut v, parity);
        if v.iter().any(|&b| b != 0) {
            for &p in &positions {
                self.flip_bytes(msg, parity, p);
            }
            return Err(Uncorrectable);
        }
        Ok(positions.len())
    }

    /// Encodes a message given as one bit (0 or 1) per element, of any length k. Returns
    /// the whole codeword, message bits first.
    ///
    /// # Panics
    /// If `msg_bits.len() != k`.
    pub fn encode_bits(&self, msg_bits: &[u8]) -> Vec<u8> {
        assert_eq!(msg_bits.len(), self.k_bits, "message length in bits");
        let mut reg = vec![0u8; self.r_bytes];
        for &b in msg_bits {
            feed_bit(&mut reg, &self.gen_aligned, b);
        }
        let mut cw = msg_bits.to_vec();
        cw.extend((0..self.r_bits).map(|q| (reg[q / 8] >> (7 - q % 8)) & 1));
        cw
    }

    fn bits_remainder(&self, cw: &[u8]) -> Vec<u8> {
        let mut reg = vec![0u8; self.r_bytes];
        for &b in &cw[..self.k_bits] {
            feed_bit(&mut reg, &self.gen_aligned, b);
        }
        for (q, &b) in cw[self.k_bits..].iter().enumerate() {
            if b & 1 != 0 {
                reg[q / 8] ^= 0x80 >> (q % 8);
            }
        }
        reg
    }

    /// Decodes a codeword given as one bit per element (length n), in place. Same
    /// contract as [`decode`](Self::decode).
    ///
    /// # Panics
    /// If `cw.len() != n`.
    pub fn decode_bits(&self, cw: &mut [u8]) -> std::result::Result<usize, Uncorrectable> {
        assert_eq!(cw.len(), self.n_bits, "codeword length in bits");
        let s = self.bits_remainder(cw);
        if s.iter().all(|&b| b == 0) {
            return Ok(0);
        }
        let positions = self.locate(&s)?;
        for &p in &positions {
            cw[p] ^= 1;
        }
        if self.bits_remainder(cw).iter().any(|&b| b != 0) {
            for &p in &positions {
                cw[p] ^= 1;
            }
            return Err(Uncorrectable);
        }
        Ok(positions.len())
    }

    /// From the remainder s(x) = r(x) mod g(x) (left-aligned), finds the serial
    /// positions of the errors: syndromes, Berlekamp–Massey, Chien search.
    fn locate(&self, s: &[u8]) -> std::result::Result<Vec<usize>, Uncorrectable> {
        let gf = &self.gf;
        let ord = gf.order() as usize;
        let t2 = 2 * self.t;
        // S_j = r(alpha^j) = s(alpha^j) because g(alpha^j) = 0 for j = 1..2t.
        let mut synd = vec![0u16; t2 + 1];
        for q in 0..self.r_bits {
            if s[q / 8] & (0x80 >> (q % 8)) != 0 {
                let d = self.r_bits - 1 - q;
                for j in (1..=t2).step_by(2) {
                    synd[j] ^= gf.exp_raw((j * d) % ord);
                }
            }
        }
        for j in (2..=t2).step_by(2) {
            synd[j] = gf.square(synd[j / 2]);
        }
        let syn = &synd[1..];

        // Berlekamp–Massey: shortest LFSR C(x) generating S_1..S_2t.
        let mut c = vec![0u16; t2 + 1];
        c[0] = 1;
        let mut b = c.clone();
        let mut l = 0usize;
        let mut shift = 1usize;
        let mut b_disc: u16 = 1;
        for nn in 0..t2 {
            let mut d = syn[nn];
            for (i, &ci) in c.iter().enumerate().take(l + 1).skip(1) {
                d ^= gf.mul(ci, syn[nn - i]);
            }
            if d == 0 {
                shift += 1;
                continue;
            }
            let coef = gf.div(d, b_disc);
            let prev = if 2 * l <= nn { Some(c.clone()) } else { None };
            let len = c.len();
            for (i, &bi) in b.iter().enumerate() {
                if bi != 0 && i + shift < len {
                    c[i + shift] ^= gf.mul(coef, bi);
                }
            }
            if let Some(prev) = prev {
                l = nn + 1 - l;
                b = prev;
                b_disc = d;
                shift = 1;
            } else {
                shift += 1;
            }
        }
        if l == 0 || l > self.t || c[l] == 0 {
            return Err(Uncorrectable);
        }

        // Chien search over the n real positions: an error at degree d makes
        // alpha^(-d) a root of the locator. Track log(lambda_i) - i*d (mod 2^m - 1).
        let mut terms: Vec<(usize, usize)> = c[1..=l]
            .iter()
            .enumerate()
            .filter(|(_, &ci)| ci != 0)
            .map(|(i, &ci)| (gf.log(ci) as usize, (i + 1) % ord))
            .collect();
        let mut roots = Vec::with_capacity(l);
        for d in 0..self.n_bits {
            let mut sum = 1u16;
            for &(e, _) in &terms {
                sum ^= gf.exp_raw(e);
            }
            if sum == 0 {
                roots.push(self.n_bits - 1 - d);
                if roots.len() == l {
                    break;
                }
            }
            for (e, step) in terms.iter_mut() {
                *e = if *e >= *step {
                    *e - *step
                } else {
                    *e + ord - *step
                };
            }
        }
        if roots.len() != l {
            return Err(Uncorrectable);
        }
        Ok(roots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prng::SplitMix64;

    fn poly_from_mask(mask: u32) -> Vec<u8> {
        let deg = 31 - mask.leading_zeros() as usize;
        (0..=deg).map(|d| ((mask >> d) & 1) as u8).collect()
    }

    #[test]
    fn textbook_generator_polynomials() {
        // Lin & Costello, section 6.1: (15,7) t=2 and (15,5) t=3 with p = x^4 + x + 1.
        let gf4 = Gf::new(4, None).unwrap();
        assert_eq!(generator_polynomial(&gf4, 2), poly_from_mask(0x1D1));
        assert_eq!(generator_polynomial(&gf4, 3), poly_from_mask(0x537));
        // (31,21) t=2 with p = x^5 + x^2 + 1.
        let gf5 = Gf::new(5, None).unwrap();
        assert_eq!(generator_polynomial(&gf5, 2), poly_from_mask(0x769));
    }

    #[test]
    fn parity_bits_matches_generator_degree() {
        for m in 3..=14 {
            let gf = Gf::new(m, None).unwrap();
            for t in [1u32, 2, 3, 5, 8] {
                if 2 * t as usize >= gf.order() as usize {
                    continue;
                }
                let g = generator_polynomial(&gf, t as usize);
                assert_eq!(parity_bits(m, t).unwrap(), g.len() - 1, "m={m} t={t}");
                assert!(g.len() - 1 <= (m * t) as usize);
            }
        }
        assert_eq!(parity_bits(13, 8).unwrap(), 104);
        assert!(parity_bits(4, 8).is_err());
    }

    fn all_patterns(n: usize, w: usize) -> Vec<Vec<usize>> {
        fn rec(n: usize, w: usize, start: usize, cur: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
            if cur.len() == w {
                out.push(cur.clone());
                return;
            }
            for i in start..n {
                cur.push(i);
                rec(n, w, i + 1, cur, out);
                cur.pop();
            }
        }
        let mut out = Vec::new();
        rec(n, w, 0, &mut Vec::new(), &mut out);
        out
    }

    fn distance(a: &[u8], b: &[u8]) -> usize {
        a.iter().zip(b).filter(|(x, y)| x != y).count()
    }

    #[test]
    fn exhaustive_15_7() {
        let code = BchCode::new(&BchParams::new(4, 2), 7).unwrap();
        assert_eq!(code.codeword_bits(), 15);
        let patterns: Vec<Vec<usize>> = (0..=3).flat_map(|w| all_patterns(15, w)).collect();
        for msg in 0u32..128 {
            let bits: Vec<u8> = (0..7).map(|i| ((msg >> (6 - i)) & 1) as u8).collect();
            let cw = code.encode_bits(&bits);
            for p in &patterns {
                let mut rx = cw.clone();
                for &i in p {
                    rx[i] ^= 1;
                }
                let before = rx.clone();
                match code.decode_bits(&mut rx) {
                    Ok(n) if p.len() <= 2 => {
                        assert_eq!(n, p.len());
                        assert_eq!(rx, cw);
                    }
                    Ok(n) => {
                        // Beyond t: a bounded-distance decoder may only land on a
                        // codeword within distance t of what it received.
                        assert!(n <= 2 && distance(&rx, &before) == n);
                        assert_eq!(code.bits_remainder(&rx).iter().max(), Some(&0));
                    }
                    Err(Uncorrectable) => {
                        assert!(p.len() > 2, "failed on {p:?}");
                        assert_eq!(rx, before);
                    }
                }
            }
        }
    }

    #[test]
    fn exhaustive_errors_31_16() {
        let code = BchCode::new(&BchParams::new(5, 3), 16).unwrap();
        assert_eq!(code.parity_bits(), 15);
        let mut rng = SplitMix64::new(3116);
        // Every message encodes to a codeword that decodes clean.
        for msg in 0u32..(1 << 16) {
            let bits: Vec<u8> = (0..16).map(|i| ((msg >> i) & 1) as u8).collect();
            let mut cw = code.encode_bits(&bits);
            assert_eq!(code.decode_bits(&mut cw), Ok(0));
        }
        // Every error pattern of weight <= 3 on a few messages.
        let patterns: Vec<Vec<usize>> = (1..=3).flat_map(|w| all_patterns(31, w)).collect();
        for _ in 0..4 {
            let bits: Vec<u8> = (0..16).map(|_| rng.below(2) as u8).collect();
            let cw = code.encode_bits(&bits);
            for p in &patterns {
                let mut rx = cw.clone();
                for &i in p {
                    rx[i] ^= 1;
                }
                assert_eq!(code.decode_bits(&mut rx), Ok(p.len()), "{p:?}");
                assert_eq!(rx, cw);
            }
        }
    }

    #[test]
    fn byte_api_with_short_parity() {
        // r = 4 < 8 exercises the bitwise path of the byte API.
        let code = BchCode::new(&BchParams::new(4, 1), 8).unwrap();
        assert_eq!((code.parity_bits(), code.parity_bytes()), (4, 1));
        for v in 0u8..=255 {
            let msg = [v];
            let parity = code.encode(&msg);
            assert_eq!(parity[0] & 0x0F, 0, "pad bits are zero");
            for e in 0..12 {
                let (mut m2, mut p2) = (msg, parity.clone());
                if e < 8 {
                    m2[0] ^= 0x80 >> e;
                } else {
                    p2[0] ^= 0x80 >> (e - 8);
                }
                assert_eq!(code.decode(&mut m2, &mut p2), Ok(1));
                assert_eq!((m2, p2), (msg, parity.clone()));
            }
            // A flipped pad bit is not an error.
            let (mut m2, mut p2) = (msg, parity.clone());
            p2[0] ^= 0x01;
            assert_eq!(code.decode(&mut m2, &mut p2), Ok(0));
        }
    }

    #[test]
    fn byte_api_matches_bit_api() {
        let mut rng = SplitMix64::new(42);
        for order in [BitOrder::MsbFirst, BitOrder::LsbFirst] {
            let params = BchParams {
                bit_order: order,
                ..BchParams::new(13, 4)
            };
            let code = BchCode::new(&params, 64 * 8).unwrap();
            let mut msg = vec![0u8; 64];
            rng.fill_bytes(&mut msg);
            let parity = code.encode(&msg);
            let bits: Vec<u8> = (0..64 * 8)
                .map(|i| u8::from(msg[i / 8] & order.mask(i) != 0))
                .collect();
            let cw = code.encode_bits(&bits);
            let pbits: Vec<u8> = (0..code.parity_bits())
                .map(|q| u8::from(parity[q / 8] & order.mask(q) != 0))
                .collect();
            assert_eq!(&cw[64 * 8..], &pbits[..]);
        }
    }

    #[test]
    fn lsb_first_is_bit_reversed_msb_first() {
        let msb = BchCode::new(&BchParams::new(13, 8), 512 * 8).unwrap();
        let lsb_params = BchParams {
            bit_order: BitOrder::LsbFirst,
            ..BchParams::new(13, 8)
        };
        let lsb = BchCode::new(&lsb_params, 512 * 8).unwrap();
        let mut rng = SplitMix64::new(9);
        let mut msg = vec![0u8; 512];
        rng.fill_bytes(&mut msg);
        let rev: Vec<u8> = msg.iter().map(|b| b.reverse_bits()).collect();
        let p_lsb = lsb.encode(&msg);
        let p_msb: Vec<u8> = msb.encode(&rev).iter().map(|b| b.reverse_bits()).collect();
        assert_eq!(p_lsb, p_msb);
    }

    fn random_trials(params: BchParams, k_bytes: usize, trials: usize, seed: u64) {
        let code = BchCode::new(&params, k_bytes * 8).unwrap();
        let t = code.t();
        let mut rng = SplitMix64::new(seed);
        let real_bits = k_bytes * 8 + code.parity_bits();
        let mut uncorrectable = 0;
        for trial in 0..trials {
            let mut msg = vec![0u8; k_bytes];
            rng.fill_bytes(&mut msg);
            let parity = code.encode(&msg);
            let nerr = trial % (t + 4);
            let (mut m2, mut p2) = (msg.clone(), parity.clone());
            for pos in rng.distinct(real_bits, nerr) {
                code.flip_bytes(&mut m2, &mut p2, pos);
            }
            let (m_rx, p_rx) = (m2.clone(), p2.clone());
            match code.decode(&mut m2, &mut p2) {
                Ok(n) if nerr <= t => {
                    assert_eq!(n, nerr);
                    assert_eq!((&m2, &p2), (&msg, &parity));
                }
                Ok(n) => {
                    // Miscorrection beyond t: still a codeword within distance t.
                    assert!(n <= t);
                    assert_eq!(code.encode(&m2), p2);
                }
                Err(Uncorrectable) => {
                    assert!(nerr > t, "{nerr} errors not corrected");
                    assert_eq!((m2, p2), (m_rx, p_rx));
                    uncorrectable += 1;
                }
            }
        }
        assert!(uncorrectable > 0);
    }

    #[test]
    fn random_shortened_512_byte_sector() {
        // 512 data + 2 metadata bytes, as in a common small-page layout.
        random_trials(BchParams::new(13, 8), 514, 240, 1);
        let lsb = BchParams {
            bit_order: BitOrder::LsbFirst,
            ..BchParams::new(13, 8)
        };
        random_trials(lsb, 514, 120, 2);
    }

    #[test]
    fn random_shortened_1k_sector_t40() {
        random_trials(BchParams::new(14, 40), 1028, 48, 3);
    }

    #[test]
    fn rejects_bad_parameters() {
        assert!(BchCode::new(&BchParams::new(13, 8), 1024 * 8).is_err());
        assert!(BchCode::new(&BchParams::new(13, 0), 8).is_err());
        assert!(BchCode::new(&BchParams::new(13, 8), 0).is_err());
    }
}
