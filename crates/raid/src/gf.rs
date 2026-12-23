// SPDX-License-Identifier: GPL-3.0-or-later
//! Arithmetic in GF(2^8) for the RAID-6 Q syndrome.
//!
//! The field is GF(2)[x] / (x^8 + x^4 + x^3 + x^2 + 1) (polynomial 0x11d) with
//! generator g = {02}; Q = sum over data blocks i of g^i * D_i, P = the XOR of
//! the data blocks. Two lost blocks x < y are recovered from
//! P' = D_x + D_y and Q' = g^x D_x + g^y D_y (P' and Q' being P and Q plus
//! the surviving blocks' terms): D_x = (Q' + g^y P') / (g^x + g^y),
//! D_y = P' + D_x.
//!
//! Provenance: H. Peter Anvin, "The mathematics of RAID-6" (public paper,
//! kernel.org, 2004, revised 2011), sections 1-4 (field, generator, syndrome
//! and the two-failure solution). Original code.

/// Field tables.
pub struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

impl Gf {
    /// Builds the exponent and logarithm tables.
    pub const fn new() -> Gf {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        let mut i = 0;
        while i < 255 {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
            i += 1;
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        Gf { exp, log }
    }

    /// a * b.
    pub fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            return 0;
        }
        self.exp[self.log[a as usize] as usize + self.log[b as usize] as usize]
    }

    /// a / b (b non-zero).
    pub fn div(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            return 0;
        }
        let l = self.log[a as usize] as usize + 255 - self.log[b as usize] as usize;
        self.exp[l]
    }

    /// g^i.
    pub fn pow2(&self, i: usize) -> u8 {
        self.exp[i % 255]
    }

    /// The table of `c * v` for every byte v.
    pub fn table(&self, c: u8) -> [u8; 256] {
        let mut t = [0u8; 256];
        for (v, slot) in t.iter_mut().enumerate() {
            *slot = self.mul(c, v as u8);
        }
        t
    }
}

impl Default for Gf {
    fn default() -> Self {
        Gf::new()
    }
}

/// The tables, built once.
pub static GF: Gf = Gf::new();

/// `acc ^= data`.
pub fn xor_into(acc: &mut [u8], data: &[u8]) {
    for (a, d) in acc.iter_mut().zip(data) {
        *a ^= d;
    }
}

/// `acc ^= c * data`.
pub fn mul_xor_into(acc: &mut [u8], data: &[u8], c: u8) {
    if c == 1 {
        return xor_into(acc, data);
    }
    let t = GF.table(c);
    for (a, d) in acc.iter_mut().zip(data) {
        *a ^= t[*d as usize];
    }
}

/// `buf = c * buf`.
pub fn scale(buf: &mut [u8], c: u8) {
    let t = GF.table(c);
    for b in buf.iter_mut() {
        *b = t[*b as usize];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_laws() {
        for a in 0..=255u8 {
            for b in 1..=255u8 {
                assert_eq!(GF.mul(GF.div(a, b), b), a);
            }
        }
        // g generates the multiplicative group.
        let mut seen = [false; 256];
        for i in 0..255 {
            seen[GF.pow2(i) as usize] = true;
        }
        assert_eq!(seen.iter().filter(|&&s| s).count(), 255);
        assert_eq!(GF.pow2(8), 0x1d);
    }

    #[test]
    fn two_failure_solution() {
        let d: Vec<u8> = vec![0x11, 0x77, 0xA5, 0x3C, 0x00];
        let mut p = 0u8;
        let mut q = 0u8;
        for (i, &x) in d.iter().enumerate() {
            p ^= x;
            q ^= GF.mul(GF.pow2(i), x);
        }
        let (x, y) = (1usize, 3usize);
        let mut pp = p;
        let mut qq = q;
        for (i, &v) in d.iter().enumerate() {
            if i != x && i != y {
                pp ^= v;
                qq ^= GF.mul(GF.pow2(i), v);
            }
        }
        let dx = GF.div(qq ^ GF.mul(GF.pow2(y), pp), GF.pow2(x) ^ GF.pow2(y));
        assert_eq!(dx, d[x]);
        assert_eq!(pp ^ dx, d[y]);
    }
}
