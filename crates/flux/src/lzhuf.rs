// SPDX-License-Identifier: GPL-3.0-or-later
//! LZSS with adaptive Huffman coding ("LZHUF"), the "advanced"
//! compression of Teledisk 2.x images.
//!
//! LZSS over a 4096-byte ring buffer, initially spaces, writing from 4036
//! (4096 - 60). Each step decodes one of 314 symbols with an adaptive
//! Huffman tree (frequencies start at 1; the tree is kept ordered by
//! frequency and rebuilt with halved counts when the root reaches 0x8000):
//! a symbol below 256 is a literal byte; symbol s >= 256 copies
//! s - 253 bytes (3 to 60) from the ring buffer at distance p + 1, where p
//! is 12 bits: the upper 6 with a fixed prefix code (lengths 3, 4 x3,
//! 5 x8, 6 x12, 7 x24, 8 x16, assigned canonically in order) and the lower
//! 6 bits as they are. Bits are read most significant first.
//!
//! Provenance: Haruyasu Yoshizaki and Haruhiko Okumura's published
//! description of LZHUF (LZSS with adaptive Huffman coding, 1988; the
//! algorithm as explained in Okumura's "History of Data Compression in
//! Japan" and in the Teledisk format notes, which name it as Teledisk's
//! advanced compression with the parameters above). Written from the
//! algorithm description; the update and rebuild steps are the standard
//! adaptive Huffman sibling-swap. Tested by round trip with the encoder
//! below. Original code.

const N: usize = 4096;
const F: usize = 60;
const THRESHOLD: usize = 2;
const N_CHAR: usize = 256 - THRESHOLD + F;
const T: usize = N_CHAR * 2 - 1;
const R: usize = T - 1;
const MAX_FREQ: u32 = 0x8000;

/// Code lengths of the upper 6 position bits.
fn p_len(v: usize) -> u32 {
    match v {
        0 => 3,
        1..=3 => 4,
        4..=11 => 5,
        12..=23 => 6,
        24..=47 => 7,
        _ => 8,
    }
}

/// Canonical code of the upper 6 position bits.
fn p_code(v: usize) -> u32 {
    let mut code = 0u32;
    let mut len = p_len(0);
    for k in 0..v {
        code += 1;
        let nl = p_len(k + 1);
        code <<= nl - len;
        len = nl;
    }
    code
}

struct Tree {
    freq: Vec<u32>,
    prnt: Vec<usize>,
    son: Vec<usize>,
}

impl Tree {
    fn new() -> Tree {
        let mut t = Tree {
            freq: vec![0; T + 1],
            prnt: vec![0; T + N_CHAR],
            son: vec![0; T],
        };
        for i in 0..N_CHAR {
            t.freq[i] = 1;
            t.son[i] = i + T;
            t.prnt[i + T] = i;
        }
        let (mut i, mut j) = (0, N_CHAR);
        while j <= R {
            t.freq[j] = t.freq[i] + t.freq[i + 1];
            t.son[j] = i;
            t.prnt[i] = j;
            t.prnt[i + 1] = j;
            i += 2;
            j += 1;
        }
        t.freq[T] = 0xFFFF;
        t.prnt[R] = 0;
        t
    }

    fn reconst(&mut self) {
        let mut j = 0;
        for i in 0..T {
            if self.son[i] >= T {
                self.freq[j] = self.freq[i].div_ceil(2);
                self.son[j] = self.son[i];
                j += 1;
            }
        }
        let (mut i, mut j) = (0, N_CHAR);
        while j < T {
            let f = self.freq[i] + self.freq[i + 1];
            self.freq[j] = f;
            let mut k = j - 1;
            while f < self.freq[k] {
                k -= 1;
            }
            k += 1;
            self.freq.copy_within(k..j, k + 1);
            self.freq[k] = f;
            self.son.copy_within(k..j, k + 1);
            self.son[k] = i;
            i += 2;
            j += 1;
        }
        for i in 0..T {
            let k = self.son[i];
            self.prnt[k] = i;
            if k < T {
                self.prnt[k + 1] = i;
            }
        }
    }

    fn update(&mut self, sym: usize) {
        if self.freq[R] == MAX_FREQ {
            self.reconst();
        }
        let mut c = self.prnt[sym + T];
        loop {
            self.freq[c] += 1;
            let k = self.freq[c];
            let mut l = c + 1;
            if k > self.freq[l] {
                while k > self.freq[l + 1] {
                    l += 1;
                }
                self.freq[c] = self.freq[l];
                self.freq[l] = k;
                let i = self.son[c];
                self.prnt[i] = l;
                if i < T {
                    self.prnt[i + 1] = l;
                }
                let j = self.son[l];
                self.son[l] = i;
                self.prnt[j] = c;
                if j < T {
                    self.prnt[j + 1] = c;
                }
                self.son[c] = j;
                c = l;
            }
            c = self.prnt[c];
            if c == 0 {
                break;
            }
        }
    }
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> usize {
        let b = self
            .d
            .get(self.pos / 8)
            .map_or(0, |&x| (x >> (7 - self.pos % 8)) & 1);
        self.pos += 1;
        usize::from(b)
    }
    fn left(&self) -> bool {
        self.pos < self.d.len() * 8
    }
}

/// Decompress `input`, producing at most `limit` bytes. Decoding stops at
/// the end of the input (the format has no end marker).
pub fn decompress(input: &[u8], limit: usize) -> Vec<u8> {
    let mut t = Tree::new();
    let mut buf = [b' '; N];
    let mut r = N - F;
    let mut out = Vec::with_capacity(input.len().saturating_mul(3).min(limit));
    let mut b = Bits { d: input, pos: 0 };
    let codes: Vec<(u32, u32)> = (0..64).map(|v| (p_len(v), p_code(v))).collect();
    while b.left() && out.len() < limit {
        let mut c = t.son[R];
        while c < T {
            c += b.bit();
            c = t.son[c];
        }
        let sym = c - T;
        t.update(sym);
        if sym < 256 {
            out.push(sym as u8);
            buf[r] = sym as u8;
            r = (r + 1) & (N - 1);
        } else {
            // Upper 6 bits: canonical prefix code, at most 8 bits.
            let mut code = 0u32;
            let mut len = 0u32;
            let mut upper = 0usize;
            'find: loop {
                code = (code << 1) | b.bit() as u32;
                len += 1;
                if let Some(v) = codes.iter().position(|&(l, c)| l == len && c == code) {
                    upper = v;
                    break 'find;
                }
                if len >= 8 {
                    break;
                }
            }
            let mut lower = 0usize;
            for _ in 0..6 {
                lower = (lower << 1) | b.bit();
            }
            let p = (upper << 6) | lower;
            let i = (r + N - p - 1) & (N - 1);
            let j = sym - 255 + THRESHOLD;
            for k in 0..j {
                if out.len() >= limit {
                    break;
                }
                let ch = buf[(i + k) & (N - 1)];
                out.push(ch);
                buf[r] = ch;
                r = (r + 1) & (N - 1);
            }
        }
    }
    out
}

struct BitOut {
    v: Vec<u8>,
    n: usize,
}

impl BitOut {
    fn put(&mut self, bit: u32) {
        if self.n.is_multiple_of(8) {
            self.v.push(0);
        }
        if bit != 0 {
            let last = self.v.len() - 1;
            self.v[last] |= 0x80 >> (self.n % 8);
        }
        self.n += 1;
    }
}

/// Compress `input` (literals and matches found by a short hash chain).
/// The output decompresses with [`decompress`]; used to make Teledisk test
/// images.
pub fn compress(input: &[u8]) -> Vec<u8> {
    use std::collections::HashMap;
    let mut t = Tree::new();
    let mut o = BitOut {
        v: Vec::new(),
        n: 0,
    };
    let mut recent: HashMap<[u8; 3], Vec<usize>> = HashMap::new();
    let encode = |t: &mut Tree, o: &mut BitOut, sym: usize| {
        let mut bits = Vec::new();
        let mut k = t.prnt[sym + T];
        while k != R {
            let p = t.prnt[k];
            bits.push((k - t.son[p]) as u32);
            k = p;
        }
        for &b in bits.iter().rev() {
            o.put(b);
        }
        t.update(sym);
    };
    let mut pos = 0;
    while pos < input.len() {
        let mut best = (0usize, 0usize); // (len, distance)
        if pos + 3 <= input.len() {
            let key = [input[pos], input[pos + 1], input[pos + 2]];
            if let Some(c) = recent.get(&key) {
                for &start in c.iter().rev().take(16) {
                    let dist = pos - start;
                    if dist == 0 || dist > N - 1 {
                        continue;
                    }
                    let mut l = 0;
                    while l < F && pos + l < input.len() && input[start + l] == input[pos + l] {
                        l += 1;
                    }
                    if l > best.0 {
                        best = (l, dist);
                    }
                }
            }
        }
        let step = if best.0 > THRESHOLD {
            let (len, dist) = best;
            encode(&mut t, &mut o, len + 255 - THRESHOLD);
            let p = dist - 1;
            let (upper, lower) = (p >> 6, p & 63);
            let (code, len_bits) = (p_code(upper), p_len(upper));
            for k in (0..len_bits).rev() {
                o.put((code >> k) & 1);
            }
            for k in (0..6).rev() {
                o.put(((lower >> k) & 1) as u32);
            }
            len
        } else {
            encode(&mut t, &mut o, usize::from(input[pos]));
            1
        };
        for q in pos..pos + step {
            if q + 3 <= input.len() {
                let v = recent
                    .entry([input[q], input[q + 1], input[q + 2]])
                    .or_default();
                v.push(q);
                if v.len() > 64 {
                    v.drain(..32);
                }
            }
        }
        pos += step;
    }
    o.v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_code_is_complete() {
        // Kraft sum of the position code is exactly 1.
        let s: f64 = (0..64).map(|v| 0.5f64.powi(p_len(v) as i32)).sum();
        assert!((s - 1.0).abs() < 1e-12);
        assert_eq!(p_code(0), 0b000);
        assert_eq!(p_code(1), 0b0010);
        assert_eq!(p_code(63), 0xFF);
    }

    #[test]
    fn round_trip() {
        let mut data = Vec::new();
        let mut x = 12345u32;
        for i in 0..200_000u32 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            data.push(if i % 1000 < 600 {
                (i % 7) as u8 * 3
            } else {
                (x >> 16) as u8
            });
        }
        let c = compress(&data);
        assert!(c.len() < data.len());
        let d = decompress(&c, data.len());
        assert_eq!(d, data);
    }

    #[test]
    fn hostile() {
        for seed in 0..50u8 {
            let junk: Vec<u8> = (0..500)
                .map(|i| (i as u8).wrapping_mul(seed).wrapping_add(seed))
                .collect();
            let d = decompress(&junk, 10_000);
            assert!(d.len() <= 10_000);
        }
    }
}
