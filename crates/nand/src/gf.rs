// SPDX-License-Identifier: GPL-3.0-or-later
//! Arithmetic in the finite field GF(2^m), 2 <= m <= 16, by log/antilog tables.
//!
//! # Provenance
//!
//! S. Lin and D. J. Costello, *Error Control Coding* (2nd ed.), chapter 2 (construction
//! of GF(2^m) from a primitive polynomial, power and polynomial representations). The
//! default primitive polynomials are the usual textbook choices (minimum-weight
//! primitive polynomials, as tabulated in Lin & Costello Table 2.7 and in W. W. Peterson
//! and E. J. Weldon, *Error-Correcting Codes*, Appendix C). Every polynomial, default or
//! user-supplied, is checked for primitivity when the field is built.

use crate::{Error, Result};

/// The default primitive polynomial for GF(2^m), bit i = coefficient of x^i.
pub fn default_primitive_poly(m: u32) -> Option<u32> {
    Some(match m {
        2 => 0x7,      // x^2 + x + 1
        3 => 0xB,      // x^3 + x + 1
        4 => 0x13,     // x^4 + x + 1
        5 => 0x25,     // x^5 + x^2 + 1
        6 => 0x43,     // x^6 + x + 1
        7 => 0x89,     // x^7 + x^3 + 1
        8 => 0x11D,    // x^8 + x^4 + x^3 + x^2 + 1
        9 => 0x211,    // x^9 + x^4 + 1
        10 => 0x409,   // x^10 + x^3 + 1
        11 => 0x805,   // x^11 + x^2 + 1
        12 => 0x1053,  // x^12 + x^6 + x^4 + x + 1
        13 => 0x201B,  // x^13 + x^4 + x^3 + x + 1
        14 => 0x4443,  // x^14 + x^10 + x^6 + x + 1
        15 => 0x8003,  // x^15 + x + 1
        16 => 0x1100B, // x^16 + x^12 + x^3 + x + 1
        _ => return None,
    })
}

/// GF(2^m) with primitive element alpha = x.
#[derive(Debug, Clone)]
pub struct Gf {
    m: u32,
    order: u32,
    poly: u32,
    /// exp[i] = alpha^i for i in 0..2*order (doubled to skip a modulo in `mul`).
    exp: Vec<u16>,
    /// log[a] for a != 0; log[0] is unused.
    log: Vec<u16>,
}

impl Gf {
    /// Builds GF(2^m) from `poly` (bit i = coefficient of x^i), or from the default
    /// primitive polynomial when `poly` is `None`. Fails if `poly` is not primitive.
    pub fn new(m: u32, poly: Option<u32>) -> Result<Gf> {
        if !(2..=16).contains(&m) {
            return Err(Error::InvalidEcc(format!(
                "field degree m={m} not in 2..=16"
            )));
        }
        let poly = match poly {
            Some(p) => p,
            None => default_primitive_poly(m).expect("defaults cover 2..=16"),
        };
        if poly >> m != 1 {
            return Err(Error::InvalidEcc(format!(
                "polynomial {poly:#x} does not have degree {m}"
            )));
        }
        let order = (1u32 << m) - 1;
        let mut exp = vec![0u16; 2 * order as usize];
        let mut log = vec![0u16; 1 << m];
        let mut seen = vec![false; 1 << m];
        let mut x: u32 = 1;
        for i in 0..order {
            if x == 0 || seen[x as usize] {
                return Err(Error::InvalidEcc(format!(
                    "polynomial {poly:#x} is not primitive for m={m}"
                )));
            }
            seen[x as usize] = true;
            exp[i as usize] = x as u16;
            log[x as usize] = i as u16;
            x <<= 1;
            if x & (1 << m) != 0 {
                x ^= poly;
            }
        }
        if x != 1 {
            return Err(Error::InvalidEcc(format!(
                "polynomial {poly:#x} is not primitive for m={m}"
            )));
        }
        for i in order..2 * order {
            exp[i as usize] = exp[(i - order) as usize];
        }
        Ok(Gf {
            m,
            order,
            poly,
            exp,
            log,
        })
    }

    /// The extension degree m.
    pub fn m(&self) -> u32 {
        self.m
    }

    /// The multiplicative order 2^m - 1 (also the natural BCH code length).
    pub fn order(&self) -> u32 {
        self.order
    }

    /// The primitive polynomial in use.
    pub fn poly(&self) -> u32 {
        self.poly
    }

    /// alpha^e for any integer exponent.
    pub fn alpha_pow(&self, e: i64) -> u16 {
        let r = e.rem_euclid(i64::from(self.order));
        self.exp[r as usize]
    }

    /// alpha^e for 0 <= e < 2*(2^m - 1), without reduction.
    #[inline]
    pub fn exp_raw(&self, e: usize) -> u16 {
        self.exp[e]
    }

    /// The discrete log of a non-zero element.
    #[inline]
    pub fn log(&self, a: u16) -> u32 {
        debug_assert!(a != 0);
        u32::from(self.log[a as usize])
    }

    /// Product of two elements.
    #[inline]
    pub fn mul(&self, a: u16, b: u16) -> u16 {
        if a == 0 || b == 0 {
            0
        } else {
            self.exp[self.log[a as usize] as usize + self.log[b as usize] as usize]
        }
    }

    /// Quotient a / b. Panics if `b == 0`.
    #[inline]
    pub fn div(&self, a: u16, b: u16) -> u16 {
        assert!(b != 0, "division by zero in GF(2^m)");
        if a == 0 {
            0
        } else {
            let la = self.log[a as usize] as usize;
            let lb = self.log[b as usize] as usize;
            self.exp[la + self.order as usize - lb]
        }
    }

    /// Square of an element.
    #[inline]
    pub fn square(&self, a: u16) -> u16 {
        self.mul(a, a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_polynomials_are_primitive() {
        for m in 2..=16 {
            let gf = Gf::new(m, None).unwrap();
            assert_eq!(gf.order(), (1 << m) - 1);
        }
    }

    #[test]
    fn rejects_non_primitive() {
        // x^4 + x^3 + x^2 + x + 1 is irreducible but alpha has order 5.
        assert!(Gf::new(4, Some(0x1F)).is_err());
        // Wrong degree.
        assert!(Gf::new(4, Some(0xB)).is_err());
        assert!(Gf::new(17, None).is_err());
    }

    #[test]
    fn field_axioms_small() {
        let gf = Gf::new(5, None).unwrap();
        for a in 1..32u16 {
            assert_eq!(gf.mul(a, gf.div(1, a)), 1);
            for b in 1..32u16 {
                assert_eq!(gf.mul(a, b), gf.mul(b, a));
                assert_eq!(gf.div(gf.mul(a, b), b), a);
                for c in [1u16, 7, 19] {
                    assert_eq!(gf.mul(a, b ^ c), gf.mul(a, b) ^ gf.mul(a, c));
                }
            }
        }
        assert_eq!(gf.alpha_pow(-1), gf.div(1, 2));
    }
}
