// SPDX-License-Identifier: GPL-3.0-or-later
//! LZNT1 decompression, the algorithm NTFS uses for compressed files.
//!
//! Provenance: written from Microsoft's Open Specification [MS-XCA]
//! "Xpress Compression Algorithm", section 2.5 "LZNT1 Algorithm Details" and
//! its worked example (read 2026-12-22,
//! <https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-xca/>),
//! which is also the unit-test vector below. No implementation was read.
//!
//! A buffer is a series of chunks, each holding up to 4096 bytes of output.
//! A chunk starts with a 16-bit little-endian header: bits 0-11 are the chunk
//! size in bytes minus 3 (header included), bits 12-14 the signature 3, bit 15
//! set for a compressed chunk. A header of 0 ends the buffer. An uncompressed
//! chunk carries its bytes as they are. A compressed chunk is a series of flag
//! bytes, each followed by up to eight items, one per flag bit from bit 0: a
//! clear bit is a literal byte, a set bit a 16-bit copy token whose top `M`
//! bits are the displacement minus 1 and the remaining bits the length minus
//! 3, where `M` is the largest value >= 4 with 2^(M-1) < U and `U` the number
//! of bytes this chunk has produced so far.

/// Bytes one chunk decompresses to (at most).
pub const CHUNK: usize = 4096;

/// Why a buffer could not be decompressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lznt1Error {
    /// A chunk header does not carry the signature 3.
    BadHeader(usize),
    /// A chunk runs past the end of the input.
    Truncated(usize),
    /// A copy token points before the start of its chunk.
    BadToken(usize),
}

impl std::fmt::Display for Lznt1Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Lznt1Error::BadHeader(p) => write!(f, "LZNT1: bad chunk header at byte {p}"),
            Lznt1Error::Truncated(p) => write!(f, "LZNT1: chunk at byte {p} is cut short"),
            Lznt1Error::BadToken(p) => {
                write!(f, "LZNT1: copy token at byte {p} points outside its chunk")
            }
        }
    }
}

/// Decompress `input`, producing at most `limit` bytes (the rest of the input
/// is ignored once `limit` is reached).
pub fn decompress(input: &[u8], limit: usize) -> Result<Vec<u8>, Lznt1Error> {
    let mut out = Vec::with_capacity(limit.min(1 << 20));
    let mut p = 0usize;
    while p + 2 <= input.len() && out.len() < limit {
        let h = u16::from_le_bytes([input[p], input[p + 1]]);
        if h == 0 {
            break;
        }
        if (h >> 12) & 7 != 3 {
            return Err(Lznt1Error::BadHeader(p));
        }
        let size = usize::from(h & 0x0FFF) + 3;
        let end = p + size;
        if end > input.len() {
            return Err(Lznt1Error::Truncated(p));
        }
        let body = &input[p + 2..end];
        if h & 0x8000 == 0 {
            out.extend_from_slice(body);
        } else {
            chunk(body, &mut out, p + 2)?;
        }
        p = end;
    }
    out.truncate(limit);
    Ok(out)
}

/// One compressed chunk appended to `out`. `at` is the input position of the
/// chunk body (for error messages).
fn chunk(body: &[u8], out: &mut Vec<u8>, at: usize) -> Result<(), Lznt1Error> {
    let start = out.len();
    let mut i = 0usize;
    while i < body.len() {
        let flags = body[i];
        i += 1;
        for bit in 0..8 {
            if i >= body.len() {
                break;
            }
            let u = out.len() - start;
            if u >= CHUNK {
                return Ok(());
            }
            if flags & (1 << bit) == 0 {
                out.push(body[i]);
                i += 1;
                continue;
            }
            if i + 2 > body.len() {
                return Err(Lznt1Error::Truncated(at + i));
            }
            let t = u16::from_le_bytes([body[i], body[i + 1]]);
            // M = largest value >= 4 with 2^(M-1) < U.
            let mut m = 4u32;
            while m < 12 && (1usize << m) < u {
                m += 1;
            }
            let len = usize::from(t & (0xFFFF >> m)) + 3;
            let disp = usize::from(t >> (16 - m)) + 1;
            if disp > u {
                return Err(Lznt1Error::BadToken(at + i));
            }
            i += 2;
            // Byte by byte: the source may overlap what this copy writes.
            let n = len.min(CHUNK - u);
            for _ in 0..n {
                let b = out[out.len() - disp];
                out.push(b);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example of [MS-XCA] 2.5 (LZNT1): a 142-byte NUL-terminated
    /// string compressed into 59 bytes.
    #[test]
    fn ms_xca_example() {
        let c: [u8; 59] = [
            0x38, 0xb0, 0x88, 0x46, 0x23, 0x20, 0x00, 0x20, 0x47, 0x20, 0x41, 0x00, 0x10, 0xa2,
            0x47, 0x01, 0xa0, 0x45, 0x20, 0x44, 0x00, 0x08, 0x45, 0x01, 0x50, 0x79, 0x00, 0xc0,
            0x45, 0x20, 0x05, 0x24, 0x13, 0x88, 0x05, 0xb4, 0x02, 0x4a, 0x44, 0xef, 0x03, 0x58,
            0x02, 0x8c, 0x09, 0x16, 0x01, 0x48, 0x45, 0x00, 0xbe, 0x00, 0x9e, 0x00, 0x04, 0x01,
            0x18, 0x90, 0x00,
        ];
        let want = b"F# F# G A A G F# E D D E F# F# E E F# F# G A A G F# E D D E F# E D D E E F# D E F# G F# D E F# G F# E D E A F# F# G A A G F# E D D E F# E D D\0";
        let got = decompress(&c, 1 << 16).unwrap();
        assert_eq!(got.len(), 142);
        assert_eq!(&got[..], &want[..]);
    }

    #[test]
    fn uncompressed_chunk_and_end() {
        let mut c = vec![0xFF, 0x3F];
        c.extend((0..4096).map(|i| i as u8));
        c.extend([0, 0, 9, 9]);
        let got = decompress(&c, 1 << 16).unwrap();
        assert_eq!(got.len(), 4096);
        assert_eq!(got[300], 300u16 as u8);
        assert_eq!(decompress(&c, 10).unwrap().len(), 10);
    }

    #[test]
    fn garbage_never_panics() {
        let mut x = 0x1234_5678_u32;
        for n in 0..2000 {
            let mut v = Vec::new();
            for _ in 0..(n % 300) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                v.push(x as u8);
            }
            if v.len() >= 2 {
                v[1] = (v[1] & 0x8F) | 0x30;
            }
            let _ = decompress(&v, 65536);
        }
        assert!(matches!(
            decompress(&[0x01, 0x00], 10),
            Err(Lznt1Error::BadHeader(0))
        ));
        assert!(matches!(
            decompress(&[0x05, 0xB0, 1], 10),
            Err(Lznt1Error::Truncated(0))
        ));
    }
}
