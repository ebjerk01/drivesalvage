// SPDX-License-Identifier: GPL-3.0-or-later
//! Systematic Reed-Solomon codes over GF(2^8), applied to whole blocks at once:
//! symbol `t` of a codeword is a block of bytes, and byte `x` of every block
//! forms one independent RS codeword. All codewords of a row share their erasure
//! positions, so the decoder is a matrix computed once per row.
//!
//! Code parameters: field polynomial 0x187, primitive element of the roots
//! `beta = alpha^11`, first consecutive root `beta^112`; the generator polynomial
//! with `m` roots is `g(x) = prod_{i<m} (x - beta^(112+i))`. These are the
//! CCSDS 131.0-B RS(255,223) parameters, generalised to any number of roots, and
//! the ones the public dvdisaster codec specification (v1.01, appendix C) gives
//! for RS01/RS02/RS03. A codeword of `n = k + m <= 255` symbols is a shortened
//! RS(255, 255-m) codeword: data symbols first (highest powers of x), then the
//! `m` parity symbols, which are the coefficients of `x^m d(x) mod g(x)` from
//! `x^(m-1)` down to `x^0`. The tests check the spec's generator polynomial and
//! parity example for 32 roots.
//!
//! Decoding uses erasures (positions known from checksums or mapfiles):
//! with `e <= m` erased symbols the `e` unknowns solve `e` syndrome equations
//! (a Vandermonde system, always invertible); further syndromes, when redundancy
//! is left over, confirm the result. Unknown error positions can be located per
//! codeword with [`Code::locate`] (Berlekamp-Massey started from the erasure
//! locator, Chien search) and then decoded as erasures.
//!
//! Provenance: textbook RS coding (Lin and Costello, ch. 7; Blahut, *Algebraic
//! Codes for Data Transmission*, ch. 6); parameters as cited above.

use crate::gf;

/// First consecutive root exponent (in powers of `beta`).
pub const FCR: usize = 112;
/// `beta = alpha^PRIM`.
pub const PRIM: usize = 11;

/// A shortened RS(n, k) code with `m = n - k` parity symbols.
#[derive(Debug, Clone)]
pub struct Code {
    k: usize,
    m: usize,
    /// Generator polynomial, highest power first; `gen[0] == 1`, length `m + 1`.
    gen: Vec<u8>,
    /// Encoding matrix: `enc[j * m + i]` = contribution of data symbol `j` to
    /// parity symbol `i`.
    enc: Vec<u8>,
}

impl Code {
    /// A code with `k` data and `m` parity symbols; `None` unless
    /// `k >= 1`, `m >= 1` and `k + m <= 255`.
    pub fn new(k: usize, m: usize) -> Option<Code> {
        if k == 0 || m == 0 || k + m > 255 {
            return None;
        }
        let gen = generator(m);
        // Row for data symbol j: the LFSR state after feeding a single 1 followed
        // by (k - 1 - j) zeros.
        let mut enc = vec![0u8; k * m];
        let mut par: Vec<u8> = gen[1..].to_vec();
        for j in (0..k).rev() {
            enc[j * m..(j + 1) * m].copy_from_slice(&par);
            let fb = par[0];
            for i in 0..m - 1 {
                par[i] = par[i + 1] ^ gf::mul(fb, gen[i + 1]);
            }
            par[m - 1] = gf::mul(fb, gen[m]);
        }
        Some(Code { k, m, gen, enc })
    }

    /// Data symbols per codeword.
    pub fn k(&self) -> usize {
        self.k
    }

    /// Parity symbols per codeword.
    pub fn m(&self) -> usize {
        self.m
    }

    /// Codeword length.
    pub fn n(&self) -> usize {
        self.k + self.m
    }

    /// The generator polynomial, highest power first.
    pub fn generator(&self) -> &[u8] {
        &self.gen
    }

    /// Encode one codeword of single bytes with the shift register (reference
    /// implementation, used in tests and for small jobs).
    pub fn encode_bytes(&self, data: &[u8]) -> Vec<u8> {
        assert_eq!(data.len(), self.k);
        let m = self.m;
        let mut par = vec![0u8; m];
        for &d in data {
            let fb = d ^ par[0];
            for i in 0..m - 1 {
                par[i] = par[i + 1] ^ gf::mul(fb, self.gen[i + 1]);
            }
            par[m - 1] = gf::mul(fb, self.gen[m]);
        }
        par
    }

    /// Add the contribution of data symbol `j` (a block) to the parity blocks
    /// `parity` (`m` blocks of the same length, laid out back to back).
    pub fn encode_add(&self, j: usize, data: &[u8], parity: &mut [u8]) {
        let b = data.len();
        assert_eq!(parity.len(), self.m * b);
        let row = &self.enc[j * self.m..(j + 1) * self.m];
        for (i, p) in parity.chunks_exact_mut(b).enumerate() {
            gf::mul_add(p, data, row[i]);
        }
    }

    /// Log (base alpha) of root `r`: `beta^(FCR + r)`.
    fn root_log(r: usize) -> usize {
        (PRIM * (FCR + r)) % 255
    }

    /// Coefficient of symbol `t` in syndrome `r`: `root_r ^ (n - 1 - t)`.
    fn coef(&self, t: usize, r: usize) -> u8 {
        let e = self.n() - 1 - t;
        gf::EXP[(Self::root_log(r) * e) % 255]
    }

    /// Syndrome `r` of a row of blocks (`n` blocks of `b` bytes back to back),
    /// written to `out` (`b` bytes).
    pub fn syndrome(&self, row: &[u8], b: usize, r: usize, out: &mut [u8]) {
        assert_eq!(row.len(), self.n() * b);
        out.fill(0);
        for (t, blk) in row.chunks_exact(b).enumerate() {
            gf::mul_add(out, blk, self.coef(t, r));
        }
    }

    /// Whether the first `count` syndromes of the row are all zero (the row is a
    /// codeword as far as these checks can tell).
    pub fn check(&self, row: &[u8], b: usize, count: usize) -> bool {
        let mut s = vec![0u8; b];
        (0..count.min(self.m)).all(|r| {
            self.syndrome(row, b, r, &mut s);
            s.iter().all(|&x| x == 0)
        })
    }

    /// Locate the wrong symbols of one codeword (`n` bytes, one per position)
    /// with known erasures, by the Berlekamp-Massey algorithm started from the
    /// erasure locator (errors-and-erasures decoding: `e` erasures and `t`
    /// errors with `e + 2t <= m`). Returns every position to treat as erased
    /// (the erasures and the errors found, ascending), or `None` if the word is
    /// not decodable. The values themselves are left to [`Code::solve`], which
    /// decodes whole blocks once their positions are known.
    pub fn locate(&self, word: &[u8], erased: &[usize]) -> Option<Vec<usize>> {
        let n = self.n();
        let m = self.m;
        let e = erased.len();
        if word.len() != n || e > m || erased.iter().any(|&t| t >= n) {
            return None;
        }
        let s: Vec<u8> = (0..m)
            .map(|r| {
                word.iter()
                    .enumerate()
                    .fold(0u8, |acc, (t, &c)| acc ^ gf::mul(c, self.coef(t, r)))
            })
            .collect();
        let mut pos: Vec<usize> = erased.to_vec();
        pos.sort_unstable();
        if s.iter().all(|&x| x == 0) {
            return Some(pos);
        }
        // Locator of position t: X_t = beta^(n-1-t) in the exponent base of
        // the syndromes (the first root's offset does not matter here).
        let x_of = |t: usize| gf::exp(PRIM * (n - 1 - t));
        let mut lam = vec![1u8];
        for &t in erased {
            let x = x_of(t);
            let mut nl = vec![0u8; lam.len() + 1];
            for (i, &c) in lam.iter().enumerate() {
                nl[i] ^= c;
                nl[i + 1] ^= gf::mul(c, x);
            }
            lam = nl;
        }
        let mut b = lam.clone();
        let mut l = e;
        for k in e..m {
            let mut d = 0u8;
            for (i, &c) in lam.iter().enumerate().take(l.min(k) + 1) {
                d ^= gf::mul(c, s[k - i]);
            }
            b.insert(0, 0);
            if d != 0 {
                let mut t = lam.clone();
                if t.len() < b.len() {
                    t.resize(b.len(), 0);
                }
                for (i, &c) in b.iter().enumerate() {
                    t[i] ^= gf::mul(d, c);
                }
                if 2 * l <= k + e {
                    l = k + 1 + e - l;
                    let di = gf::inv(d);
                    b = lam.iter().map(|&c| gf::mul(c, di)).collect();
                }
                lam = t;
            }
        }
        while lam.len() > 1 && lam.last() == Some(&0) {
            lam.pop();
        }
        let deg = lam.len() - 1;
        if deg != l || 2 * l > m + e {
            return None;
        }
        let mut found = Vec::new();
        for t in 0..n {
            let xi = gf::inv(x_of(t));
            let mut v = 0u8;
            let mut p = 1u8;
            for &c in &lam {
                v ^= gf::mul(c, p);
                p = gf::mul(p, xi);
            }
            if v == 0 {
                found.push(t);
            }
        }
        if found.len() != deg || !erased.iter().all(|t| found.contains(t)) {
            return None;
        }
        Some(found)
    }

    /// A solver for the erasure positions `erased` (distinct, `< n`), which also
    /// checks up to `checks` spare syndromes. `None` if more than `m` symbols are
    /// erased.
    pub fn solver(&self, erased: &[usize], checks: usize) -> Option<Solver> {
        let e = erased.len();
        if e > self.m || erased.iter().any(|&t| t >= self.n()) {
            return None;
        }
        let mut minv = vec![0u8; e * e];
        for r in 0..e {
            for (q, &t) in erased.iter().enumerate() {
                minv[r * e + q] = self.coef(t, r);
            }
        }
        if !gf::invert_matrix(&mut minv, e) {
            // Cannot happen for distinct positions (Vandermonde); treat as failure.
            return None;
        }
        Some(Solver {
            erased: erased.to_vec(),
            minv,
            checks: checks.min(self.m - e),
        })
    }

    /// Solve a row in place: the erased blocks are overwritten with the decoded
    /// values. Returns `false` if a spare syndrome is not zero afterwards (the
    /// row holds more damage than the erasures say; the row is then unreliable).
    pub fn solve(&self, s: &Solver, row: &mut [u8], b: usize) -> bool {
        assert_eq!(row.len(), self.n() * b);
        let e = s.erased.len();
        if e > 0 {
            for &t in &s.erased {
                row[t * b..(t + 1) * b].fill(0);
            }
            // S_r = sum over the known symbols; the erased ones are zero now.
            let mut synd = vec![0u8; e * b];
            for r in 0..e {
                let out = &mut synd[r * b..(r + 1) * b];
                for (t, blk) in row.chunks_exact(b).enumerate() {
                    if !s.erased.contains(&t) {
                        gf::mul_add(out, blk, self.coef(t, r));
                    }
                }
            }
            for (q, &t) in s.erased.iter().enumerate() {
                let dst = &mut row[t * b..(t + 1) * b];
                for r in 0..e {
                    gf::mul_add(dst, &synd[r * b..(r + 1) * b], s.minv[q * e + r]);
                }
            }
        }
        if s.checks == 0 {
            return true;
        }
        let mut out = vec![0u8; b];
        (e..e + s.checks).all(|r| {
            self.syndrome(row, b, r, &mut out);
            out.iter().all(|&x| x == 0)
        })
    }
}

/// Precomputed erasure decoder for one set of erasure positions.
#[derive(Debug, Clone)]
pub struct Solver {
    erased: Vec<usize>,
    minv: Vec<u8>,
    checks: usize,
}

impl Solver {
    /// Spare syndromes this solver checks.
    pub fn checks(&self) -> usize {
        self.checks
    }
}

/// `prod_{i<m} (x - beta^(FCR+i))`, highest power first.
pub fn generator(m: usize) -> Vec<u8> {
    let mut g = vec![1u8];
    for i in 0..m {
        let root = gf::EXP[Code::root_log(i)];
        // Multiply g by (x + root).
        let mut ng = vec![0u8; g.len() + 1];
        for (j, &c) in g.iter().enumerate() {
            ng[j] ^= c;
            ng[j + 1] ^= gf::mul(c, root);
        }
        g = ng;
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|h| u8::from_str_radix(h, 16).unwrap())
            .collect()
    }

    #[test]
    fn generator_matches_spec_example() {
        // dvdisaster codec specification v1.01, appendix C, 32 roots.
        let want = hex(
            "01 5b 7f 56 10 1e 0d eb 61 a5 08 2a 36 56 ab 20 71 20 ab 56 36 2a 08 a5 61 eb 0d \
             1e 10 56 7f 5b 01",
        );
        assert_eq!(generator(32), want);
    }

    #[test]
    fn parity_matches_spec_example() {
        let code = Code::new(223, 32).unwrap();
        let data: Vec<u8> = (0..223u8).collect();
        let want = hex(
            "2f bd 4f b4 74 84 94 b9 ac d5 54 62 72 12 ee b3 eb ed 41 19 1d e1 d3 63 20 ea 49 \
             29 0b 25 ab cf",
        );
        assert_eq!(code.encode_bytes(&data), want);
        // The matrix encoder agrees with the shift register.
        let mut par = vec![0u8; 32];
        for (j, &d) in data.iter().enumerate() {
            code.encode_add(j, &[d], &mut par);
        }
        assert_eq!(par, want);
    }

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn erasure_decoding_round_trips() {
        let mut seed = 99u64;
        for &(k, m) in &[
            (1usize, 1usize),
            (3, 2),
            (10, 4),
            (223, 32),
            (85, 170),
            (200, 55),
        ] {
            let code = Code::new(k, m).unwrap();
            let b = 37;
            let mut row = vec![0u8; code.n() * b];
            for x in row[..k * b].iter_mut() {
                *x = rng(&mut seed) as u8;
            }
            let (data, par) = row.split_at_mut(k * b);
            for j in 0..k {
                code.encode_add(j, &data[j * b..(j + 1) * b], par);
            }
            assert!(code.check(&row, b, m));
            for trial in 0..20 {
                let e = if trial == 0 {
                    m
                } else {
                    (rng(&mut seed) as usize) % (m + 1)
                };
                let mut pos: Vec<usize> = (0..code.n()).collect();
                for i in 0..e {
                    let j = i + (rng(&mut seed) as usize) % (pos.len() - i);
                    pos.swap(i, j);
                }
                pos.truncate(e);
                let mut damaged = row.clone();
                for &t in &pos {
                    for x in &mut damaged[t * b..(t + 1) * b] {
                        *x = rng(&mut seed) as u8;
                    }
                }
                let s = code.solver(&pos, 4).unwrap();
                assert!(code.solve(&s, &mut damaged, b));
                assert_eq!(damaged, row, "k {k} m {m} e {e}");
            }
            // An undeclared error next to the erasures is detected by the spare
            // syndromes whenever there is redundancy to spare.
            if m >= 2 {
                let mut damaged = row.clone();
                damaged[0] ^= 1;
                let s = code.solver(&[code.n() - 1], 4).unwrap();
                assert!(!code.solve(&s, &mut damaged, b));
            }
            assert!(code.solver(&(0..=m).collect::<Vec<_>>(), 0).is_none());
        }
    }

    #[test]
    fn errors_and_erasures_are_located() {
        let mut seed = 0x1234_5678u64;
        for &(k, m) in &[(223usize, 32usize), (85, 170), (247, 8), (10, 6)] {
            let code = Code::new(k, m).unwrap();
            for _ in 0..40 {
                let data: Vec<u8> = (0..k).map(|_| rng(&mut seed) as u8).collect();
                let mut word = data.clone();
                word.extend(code.encode_bytes(&data));
                let n = k + m;
                let e = (rng(&mut seed) as usize) % (m + 1);
                let t = (m - e) / 2;
                let mut pos: Vec<usize> = Vec::new();
                while pos.len() < e + t {
                    let p = (rng(&mut seed) as usize) % n;
                    if !pos.contains(&p) {
                        pos.push(p);
                    }
                }
                for &p in &pos {
                    word[p] ^= (rng(&mut seed) as u8) | 1;
                }
                let erased = &pos[..e];
                let mut got = code.locate(&word, erased).unwrap();
                got.sort_unstable();
                let mut want = pos.clone();
                want.sort_unstable();
                assert_eq!(got, want, "k {k} m {m} e {e} t {t}");
            }
        }
    }

    #[test]
    fn rejects_bad_parameters() {
        assert!(Code::new(0, 4).is_none());
        assert!(Code::new(4, 0).is_none());
        assert!(Code::new(200, 56).is_none());
        assert!(Code::new(223, 32).is_some());
    }
}
