// SPDX-License-Identifier: GPL-3.0-or-later
//! Block checksums: fletcher2, fletcher4, SHA-256, SHA-512/256 and BLAKE3,
//! and the embedded checksums of labels, uberblocks and gang headers.
//!
//! Provenance: the fletcher sums and the SHA-256 checksum as the "ZFS On-Disk
//! Specification" (2006) section 2.4 describes them (fletcher4: 32-bit words
//! summed into four 64-bit accumulators a, b, c, d; fletcher2: 64-bit words
//! into two pairs); SHA-2 from FIPS 180-4; BLAKE3 from its public
//! specification (through the `blake3` crate). The way digests are stored in
//! the four checksum words (SHA-256: big-endian 64-bit words of the digest;
//! SHA-512/256: little-endian words), the embedded-checksum trailer (magic
//! 0x0210da7ab10c7a11 followed by the checksum, computed with the trailer
//! set to the block's offset) and the BLAKE3 variant were established by
//! computing them over blocks of our own pools and comparing with the
//! stored values (`zdb -u`, `zdb -dddddd`).
//! Skein and Edon-R have no checksum crate here: blocks using them are
//! read but reported as unverified.

use sha2::{Digest, Sha256, Sha512_256};

/// The magic number of an embedded checksum trailer.
pub const ZEC_MAGIC: u64 = 0x0210_da7a_b10c_7a11;

/// Name of a checksum function number as recorded in block pointers.
pub fn name(code: u8) -> &'static str {
    match code {
        0 => "inherit",
        1 => "on",
        2 => "off",
        3 => "label",
        4 => "gang_header",
        5 => "zilog",
        6 => "fletcher2",
        7 => "fletcher4",
        8 => "sha256",
        9 => "zilog2",
        10 => "noparity",
        11 => "sha512",
        12 => "skein",
        13 => "edonr",
        14 => "blake3",
        _ => "unknown",
    }
}

/// Outcome of checking a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The checksum matches.
    Ok,
    /// The checksum does not match.
    Bad,
    /// No checksum recorded (`off`) or the function is not implemented:
    /// the data cannot be verified.
    Unverified,
}

fn words_le(b: &[u8]) -> impl Iterator<Item = u64> + '_ {
    b.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c))
}
fn words_be(b: &[u8]) -> impl Iterator<Item = u64> + '_ {
    b.as_chunks::<8>().0.iter().map(|c| u64::from_be_bytes(*c))
}

/// Fletcher-4 over 32-bit words in the given byte order.
pub fn fletcher4(data: &[u8], le: bool) -> [u64; 4] {
    let (mut a, mut b, mut c, mut d) = (0u64, 0u64, 0u64, 0u64);
    for w in data.as_chunks::<4>().0 {
        let v = u64::from(if le {
            u32::from_le_bytes(*w)
        } else {
            u32::from_be_bytes(*w)
        });
        a = a.wrapping_add(v);
        b = b.wrapping_add(a);
        c = c.wrapping_add(b);
        d = d.wrapping_add(c);
    }
    [a, b, c, d]
}

/// Fletcher-2 over pairs of 64-bit words in the given byte order.
pub fn fletcher2(data: &[u8], le: bool) -> [u64; 4] {
    let (mut a0, mut a1, mut b0, mut b1) = (0u64, 0u64, 0u64, 0u64);
    for p in data.as_chunks::<16>().0 {
        let (h, l) = p.split_at(8);
        let p: [[u8; 8]; 2] = [
            h.try_into().unwrap_or([0; 8]),
            l.try_into().unwrap_or([0; 8]),
        ];
        let (w0, w1) = if le {
            (u64::from_le_bytes(p[0]), u64::from_le_bytes(p[1]))
        } else {
            (u64::from_be_bytes(p[0]), u64::from_be_bytes(p[1]))
        };
        a0 = a0.wrapping_add(w0);
        a1 = a1.wrapping_add(w1);
        b0 = b0.wrapping_add(a0);
        b1 = b1.wrapping_add(a1);
    }
    [a0, a1, b0, b1]
}

fn digest_words(d: &[u8]) -> [u64; 4] {
    let mut w = [0u64; 4];
    for (i, x) in words_be(d).take(4).enumerate() {
        w[i] = x;
    }
    w
}

/// SHA-256 as four big-endian words.
pub fn sha256(data: &[u8]) -> [u64; 4] {
    digest_words(&Sha256::digest(data))
}

/// SHA-512/256 as four little-endian words.
pub fn sha512_256(data: &[u8]) -> [u64; 4] {
    let d = Sha512_256::digest(data);
    let mut w = [0u64; 4];
    for (i, x) in words_le(&d).take(4).enumerate() {
        w[i] = x;
    }
    w
}

/// The BLAKE3 candidates: keyed with the pool's salt when there is one,
/// and plain; each as big- and little-endian words.
fn blake3_candidates(data: &[u8], salt: Option<&[u8; 32]>) -> Vec<[u64; 4]> {
    let mut hs = vec![*blake3::hash(data).as_bytes()];
    if let Some(k) = salt {
        hs.push(*blake3::keyed_hash(k, data).as_bytes());
    }
    let mut out = Vec::new();
    for h in hs {
        out.push(digest_words(&h));
        let mut w = [0u64; 4];
        for (i, x) in words_le(&h).take(4).enumerate() {
            w[i] = x;
        }
        out.push(w);
    }
    out
}

/// Check `data` against the stored checksum with function `code`.
/// `le` is the byte order of the block; `salt` the pool's checksum salt.
pub fn verify(code: u8, data: &[u8], le: bool, want: &[u64; 4], salt: Option<&[u8; 32]>) -> Check {
    let got = match code {
        2 => return Check::Unverified,
        6 => fletcher2(data, le),
        // "on" and the ZIL use fletcher4 in the pools we can create.
        1 | 7 | 9 => fletcher4(data, le),
        5 => fletcher2(data, le),
        3 | 4 | 8 => sha256(data),
        // SHA-512/256 digest as little-endian words (observed: unlike
        // SHA-256, whose words are big-endian).
        11 => sha512_256(data),
        14 => {
            return if blake3_candidates(data, salt).iter().any(|w| w == want) {
                Check::Ok
            } else {
                Check::Bad
            }
        }
        _ => return Check::Unverified,
    };
    if &got == want {
        Check::Ok
    } else {
        Check::Bad
    }
}

/// Byte order of an embedded checksum trailer at the end of `blk`, from
/// its magic: `Some(true)` little-endian.
pub fn trailer_order(blk: &[u8]) -> Option<bool> {
    let t = blk.len().checked_sub(40)?;
    let m = blk.get(t..t + 8)?;
    let le = u64::from_le_bytes(m.try_into().ok()?);
    if le == ZEC_MAGIC {
        Some(true)
    } else if le.swap_bytes() == ZEC_MAGIC {
        Some(false)
    } else {
        None
    }
}

/// Verify a block with an embedded SHA-256 trailer (labels, uberblocks,
/// gang headers): the checksum is computed with the trailer's checksum set
/// to `verifier`. `None` when there is no trailer magic.
pub fn verify_embedded(blk: &[u8], verifier: [u64; 4]) -> Option<bool> {
    let le = trailer_order(blk)?;
    let t = blk.len() - 32;
    let mut want = [0u64; 4];
    let mut b = blk.to_vec();
    for i in 0..4 {
        let s = &blk[t + i * 8..t + i * 8 + 8];
        let s: [u8; 8] = s.try_into().ok()?;
        want[i] = if le {
            u64::from_le_bytes(s)
        } else {
            u64::from_be_bytes(s)
        };
        let v = if le {
            verifier[i].to_le_bytes()
        } else {
            verifier[i].to_be_bytes()
        };
        b[t + i * 8..t + i * 8 + 8].copy_from_slice(&v);
    }
    Some(sha256(&b) == want)
}

/// Write an embedded SHA-256 trailer (little-endian) into `blk` for
/// `verifier` (test fixtures).
pub fn seal_embedded(blk: &mut [u8], verifier: [u64; 4]) {
    let n = blk.len();
    blk[n - 40..n - 32].copy_from_slice(&ZEC_MAGIC.to_le_bytes());
    for i in 0..4 {
        blk[n - 32 + i * 8..n - 24 + i * 8].copy_from_slice(&verifier[i].to_le_bytes());
    }
    let c = sha256(blk);
    for i in 0..4 {
        blk[n - 32 + i * 8..n - 24 + i * 8].copy_from_slice(&c[i].to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fletcher4_known_values() {
        // Hand-computed: words 1, 2 -> a=3, b=1+3=4, c=1+4=5, d=1+5=6.
        let mut d = Vec::new();
        d.extend_from_slice(&1u32.to_le_bytes());
        d.extend_from_slice(&2u32.to_le_bytes());
        assert_eq!(fletcher4(&d, true), [3, 4, 5, 6]);
        let mut e = Vec::new();
        e.extend_from_slice(&1u32.to_be_bytes());
        e.extend_from_slice(&2u32.to_be_bytes());
        assert_eq!(fletcher4(&e, false), [3, 4, 5, 6]);
        assert_eq!(
            fletcher2(&[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0], true),
            [1, 2, 1, 2]
        );
    }

    #[test]
    fn embedded_trailer_round_trip() {
        let mut b = vec![7u8; 4096];
        seal_embedded(&mut b, [0x2_4000, 0, 0, 0]);
        assert_eq!(verify_embedded(&b, [0x2_4000, 0, 0, 0]), Some(true));
        assert_eq!(verify_embedded(&b, [0x2_5000, 0, 0, 0]), Some(false));
        b[100] ^= 1;
        assert_eq!(verify_embedded(&b, [0x2_4000, 0, 0, 0]), Some(false));
        assert_eq!(verify_embedded(&[0u8; 100], [0; 4]), None);
    }

    #[test]
    fn sha_words_are_big_endian() {
        // SHA-256("abc") = ba7816bf 8f01cfea ...
        assert_eq!(sha256(b"abc")[0], 0xba78_16bf_8f01_cfea);
        assert_eq!(verify(8, b"abc", true, &sha256(b"abc"), None), Check::Ok);
        assert_eq!(verify(13, b"abc", true, &[0; 4], None), Check::Unverified);
    }
}
