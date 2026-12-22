// SPDX-License-Identifier: GPL-3.0-or-later
//! Arithmetic in GF(2^8) with the field generator polynomial 0x187
//! (x^8 + x^7 + x^2 + x + 1), and bulk multiply-accumulate over byte slices.
//!
//! Provenance: textbook finite-field arithmetic (Lin and Costello, *Error Control
//! Coding*, ch. 2). The polynomial 0x187 and the primitive element 2 are the ones
//! CCSDS 131.0-B uses for its RS(255,223) code and the public dvdisaster codec
//! specification (v1.01, appendix C) names for RS01/RS02/RS03; both our own format
//! and the dvdisaster readers use them, so one tested field serves both. The
//! spec's log and anti-log tables are checked in the tests below.

/// The field generator polynomial, with the x^8 term.
pub const POLY: u16 = 0x187;

const fn build_exp() -> [u8; 512] {
    let mut t = [0u8; 512];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        t[i] = x as u8;
        t[i + 255] = x as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= POLY;
        }
        i += 1;
    }
    // exp[510], exp[511] stay unused (0).
    t
}

const fn build_log(exp: &[u8; 512]) -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 255 {
        t[exp[i] as usize] = i as u8;
        i += 1;
    }
    // log(0) is undefined; the spec's table shows ff, which we also store.
    t[0] = 0xff;
    t
}

/// Anti-logarithms: `EXP[i] = 2^i`, doubled so that `EXP[a + b]` needs no reduction.
pub static EXP: [u8; 512] = build_exp();
/// Logarithms base 2; `LOG[0]` is a placeholder (0xff).
pub static LOG: [u8; 256] = build_log(&EXP);

const fn build_mul() -> [[u8; 256]; 256] {
    let exp = build_exp();
    let log = build_log(&exp);
    let mut t = [[0u8; 256]; 256];
    let mut a = 1;
    while a < 256 {
        let mut b = 1;
        while b < 256 {
            t[a][b] = exp[log[a] as usize + log[b] as usize];
            b += 1;
        }
        a += 1;
    }
    t
}

/// Full multiplication table: `MUL[a][b] = a * b`.
pub static MUL: [[u8; 256]; 256] = build_mul();

/// `a * b`.
#[inline]
pub fn mul(a: u8, b: u8) -> u8 {
    MUL[a as usize][b as usize]
}

/// `2^e` for any exponent (reduced mod 255).
#[inline]
pub fn exp(e: usize) -> u8 {
    EXP[e % 255]
}

/// `a^-1`; `a` must not be 0.
#[inline]
pub fn inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    EXP[255 - LOG[a as usize] as usize]
}

/// `a^e` (with `0^0 = 1`).
pub fn pow(a: u8, e: usize) -> u8 {
    if e == 0 {
        return 1;
    }
    if a == 0 {
        return 0;
    }
    EXP[(LOG[a as usize] as usize * (e % 255)) % 255]
}

/// `dst[i] ^= c * src[i]` for every byte. `dst` and `src` must have equal length.
pub fn mul_add(dst: &mut [u8], src: &[u8], c: u8) {
    assert_eq!(dst.len(), src.len());
    match c {
        0 => {}
        1 => xor_into(dst, src),
        _ => {
            if crate::simd::mul_add(dst, src, c) {
                return;
            }
            mul_add_scalar(dst, src, c);
        }
    }
}

/// Portable `dst[i] ^= c * src[i]`.
pub fn mul_add_scalar(dst: &mut [u8], src: &[u8], c: u8) {
    let row = &MUL[c as usize];
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= row[*s as usize];
    }
}

/// `dst[i] = c * dst[i]` for every byte.
pub fn mul_in_place(dst: &mut [u8], c: u8) {
    match c {
        1 => {}
        0 => dst.fill(0),
        _ => {
            let row = &MUL[c as usize];
            for d in dst.iter_mut() {
                *d = row[*d as usize];
            }
        }
    }
}

/// `dst[i] ^= src[i]`, eight bytes at a time.
pub fn xor_into(dst: &mut [u8], src: &[u8]) {
    assert_eq!(dst.len(), src.len());
    let (dc, dr) = dst.as_chunks_mut::<8>();
    let (sc, sr) = src.as_chunks::<8>();
    for (d, s) in dc.iter_mut().zip(sc) {
        *d = (u64::from_ne_bytes(*d) ^ u64::from_ne_bytes(*s)).to_ne_bytes();
    }
    for (d, s) in dr.iter_mut().zip(sr) {
        *d ^= s;
    }
}

/// Low- and high-nibble product tables for `c`: `c * x = lo[x & 15] ^ hi[x >> 4]`.
pub fn nibble_tables(c: u8) -> ([u8; 16], [u8; 16]) {
    let mut lo = [0u8; 16];
    let mut hi = [0u8; 16];
    for i in 0..16u8 {
        lo[i as usize] = mul(c, i);
        hi[i as usize] = mul(c, i << 4);
    }
    (lo, hi)
}

/// Invert the square matrix `m` (row-major, `n` x `n`) in place by Gauss-Jordan
/// elimination. Returns `false` if it is singular.
pub fn invert_matrix(m: &mut [u8], n: usize) -> bool {
    assert_eq!(m.len(), n * n);
    let mut inv = vec![0u8; n * n];
    for i in 0..n {
        inv[i * n + i] = 1;
    }
    for col in 0..n {
        let Some(p) = (col..n).find(|&r| m[r * n + col] != 0) else {
            return false;
        };
        if p != col {
            for j in 0..n {
                m.swap(p * n + j, col * n + j);
                inv.swap(p * n + j, col * n + j);
            }
        }
        let f = self::inv(m[col * n + col]);
        for j in 0..n {
            m[col * n + j] = mul(m[col * n + j], f);
            inv[col * n + j] = mul(inv[col * n + j], f);
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let g = m[r * n + col];
            if g == 0 {
                continue;
            }
            for j in 0..n {
                m[r * n + j] ^= mul(g, m[col * n + j]);
                inv[r * n + j] ^= mul(g, inv[col * n + j]);
            }
        }
    }
    m.copy_from_slice(&inv);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_match_the_dvdisaster_spec_appendix_c() {
        // Table 3 (anti-log), first and last rows, and table 2 (log), first rows.
        assert_eq!(
            &EXP[..16],
            &[
                0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x87, 0x89, 0x95, 0xad, 0xdd, 0x3d,
                0x7a, 0xf4
            ]
        );
        assert_eq!(
            &EXP[0xf0..0xff],
            &[
                0x33, 0x66, 0xcc, 0x1f, 0x3e, 0x7c, 0xf8, 0x77, 0xee, 0x5b, 0xb6, 0xeb, 0x51, 0xa2,
                0xc3
            ]
        );
        assert_eq!(
            &LOG[..16],
            &[
                0xff, 0x00, 0x01, 0x63, 0x02, 0xc6, 0x64, 0x6a, 0x03, 0xcd, 0xc7, 0xbc, 0x65, 0x7e,
                0x6b, 0x2a
            ]
        );
        assert_eq!(LOG[0xff], 0xb7);
    }

    #[test]
    fn field_axioms() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1);
            assert_eq!(pow(a, 255), 1);
            for b in [1u8, 2, 0x53, 0xca, 0xff] {
                assert_eq!(mul(a, b), mul(b, a));
                assert_eq!(
                    LOG[mul(a, b) as usize] as usize,
                    (LOG[a as usize] as usize + LOG[b as usize] as usize) % 255
                );
            }
            let (lo, hi) = nibble_tables(a);
            for x in 0..=255u8 {
                assert_eq!(lo[(x & 15) as usize] ^ hi[(x >> 4) as usize], mul(a, x));
            }
        }
    }

    #[test]
    fn bulk_kernels_agree() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        };
        for len in [0usize, 1, 7, 31, 32, 33, 64, 100, 2048, 2352] {
            let src: Vec<u8> = (0..len).map(|_| next()).collect();
            let base: Vec<u8> = (0..len).map(|_| next()).collect();
            for c in [0u8, 1, 2, 0x8e, 0xff] {
                let mut a = base.clone();
                let mut b = base.clone();
                mul_add(&mut a, &src, c);
                mul_add_scalar(&mut b, &src, c);
                assert_eq!(a, b, "len {len} c {c}");
            }
        }
    }

    #[test]
    fn matrix_inversion() {
        // A Vandermonde matrix is invertible; its inverse times itself is I.
        let n = 5;
        let mut m = vec![0u8; n * n];
        for r in 0..n {
            for c in 0..n {
                m[r * n + c] = pow(exp(c + 3), r);
            }
        }
        let orig = m.clone();
        assert!(invert_matrix(&mut m, n));
        for r in 0..n {
            for c in 0..n {
                let mut s = 0u8;
                for k in 0..n {
                    s ^= mul(orig[r * n + k], m[k * n + c]);
                }
                assert_eq!(s, u8::from(r == c));
            }
        }
        let mut z = vec![1u8, 2, 1, 2];
        assert!(!invert_matrix(&mut z, 2));
    }
}
