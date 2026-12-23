// SPDX-License-Identifier: GPL-3.0-or-later
//! LZO1X decompression (bounded, never panics on hostile input).
//!
//! Provenance: written from the Linux kernel document "LZO stream format as
//! understood by Linux's LZO decompressor" (Documentation/staging/lzo.rst,
//! Willy Tarreau and Dave Rodgman), which describes the instruction
//! encoding byte by byte. No LZO implementation was read. Checked against
//! data compressed by the kernel (btrfs `compress=lzo` extents made by
//! `mkfs.btrfs --compress lzo` and by a mounted file system).

/// Why a stream could not be decompressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LzoError {
    /// The input ended inside an instruction.
    Truncated,
    /// A copy reaches before the start of the output.
    BadDistance,
    /// The output would exceed the limit.
    TooLong,
    /// An instruction not valid at that place.
    Invalid,
}

impl std::fmt::Display for LzoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LzoError::Truncated => "LZO stream truncated",
            LzoError::BadDistance => "LZO back-reference before the start of the data",
            LzoError::TooLong => "LZO output longer than expected",
            LzoError::Invalid => "invalid LZO instruction",
        })
    }
}

struct In<'a> {
    b: &'a [u8],
    p: usize,
}

impl In<'_> {
    fn byte(&mut self) -> Result<u8, LzoError> {
        let v = *self.b.get(self.p).ok_or(LzoError::Truncated)?;
        self.p += 1;
        Ok(v)
    }
    fn le16(&mut self) -> Result<usize, LzoError> {
        let a = self.byte()? as usize;
        let b = self.byte()? as usize;
        Ok(a | (b << 8))
    }
    /// The variable-length extension: zero bytes add 255 each, then the
    /// first non-zero byte.
    fn ext(&mut self) -> Result<usize, LzoError> {
        let mut n = 0usize;
        loop {
            let v = self.byte()?;
            if v != 0 {
                return Ok(n + v as usize);
            }
            n += 255;
            if n > 1 << 30 {
                return Err(LzoError::TooLong);
            }
        }
    }
}

fn literals(i: &mut In<'_>, out: &mut Vec<u8>, n: usize, max: usize) -> Result<(), LzoError> {
    if out.len() + n > max {
        return Err(LzoError::TooLong);
    }
    let s = i.b.get(i.p..i.p + n).ok_or(LzoError::Truncated)?;
    out.extend_from_slice(s);
    i.p += n;
    Ok(())
}

fn copy(out: &mut Vec<u8>, dist: usize, len: usize, max: usize) -> Result<(), LzoError> {
    if dist == 0 || dist > out.len() {
        return Err(LzoError::BadDistance);
    }
    if out.len() + len > max {
        return Err(LzoError::TooLong);
    }
    let start = out.len() - dist;
    for k in 0..len {
        let v = out[start + k];
        out.push(v);
    }
    Ok(())
}

/// Decompress one LZO1X stream (up to its end marker) into at most `max`
/// bytes. Returns the output and the number of input bytes used.
pub fn decompress(src: &[u8], max: usize) -> Result<(Vec<u8>, usize), LzoError> {
    let mut i = In { b: src, p: 0 };
    let mut out = Vec::with_capacity(max.min(1 << 20));
    let mut state;
    // First byte.
    let first = *src.first().ok_or(LzoError::Truncated)?;
    let mut op;
    if first == 17 && src.len() >= 5 {
        // Bitstream version byte (only version 1, LZO-RLE, has meaning).
        i.p = 2;
        op = i.byte()?;
        state = 0;
    } else if first >= 18 {
        i.p = 1;
        let n = first as usize - 17;
        literals(&mut i, &mut out, n, max)?;
        state = if n >= 4 { 4 } else { n };
        op = i.byte()?;
    } else {
        i.p = 1;
        op = first;
        state = 0;
    }
    loop {
        let s; // literals after the instruction
        if op < 16 {
            if state == 0 {
                let len = if op == 0 {
                    3 + 15 + i.ext()?
                } else {
                    3 + op as usize
                };
                literals(&mut i, &mut out, len, max)?;
                state = 4;
                op = i.byte()?;
                continue;
            }
            let h = i.byte()? as usize;
            let d = ((op >> 2) & 3) as usize;
            s = (op & 3) as usize;
            if state < 4 {
                copy(&mut out, (h << 2) + d + 1, 2, max)?;
            } else {
                copy(&mut out, (h << 2) + d + 2049, 3, max)?;
            }
        } else if op < 32 {
            let l = (op & 7) as usize;
            let len = 2 + if l == 0 { 7 + i.ext()? } else { l };
            let v = i.le16()?;
            s = v & 3;
            let dist = 16384 + (((op >> 3) & 1) as usize) * 16384 + (v >> 2);
            if dist == 16384 {
                // End of stream.
                return Ok((out, i.p));
            }
            copy(&mut out, dist, len, max)?;
        } else if op < 64 {
            let l = (op & 31) as usize;
            let len = 2 + if l == 0 { 31 + i.ext()? } else { l };
            let v = i.le16()?;
            s = v & 3;
            copy(&mut out, (v >> 2) + 1, len, max)?;
        } else if op < 128 {
            let len = 3 + ((op >> 5) & 1) as usize;
            let d = ((op >> 2) & 7) as usize;
            s = (op & 3) as usize;
            let h = i.byte()? as usize;
            copy(&mut out, (h << 3) + d + 1, len, max)?;
        } else {
            let len = 5 + ((op >> 5) & 3) as usize;
            let d = ((op >> 2) & 7) as usize;
            s = (op & 3) as usize;
            let h = i.byte()? as usize;
            copy(&mut out, (h << 3) + d + 1, len, max)?;
        }
        literals(&mut i, &mut out, s, max)?;
        state = s;
        op = i.byte()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_run_and_copy() {
        // 0x00 0x10: long literal run of 3+15+16 = 34 bytes; then a
        // 001LLLLL copy and the end marker 0x11 0x00 0x00.
        let text = b"hello btrfs compression test line\n";
        let mut s = vec![0x00, 0x10];
        s.extend_from_slice(text);
        // Copy 34 bytes from distance 34: 001 00000 + ext(34-2-31=1) + le16((33)<<2).
        s.push(0x20);
        s.push(1);
        s.extend_from_slice(&((33u16) << 2).to_le_bytes());
        s.extend_from_slice(&[0x11, 0, 0]);
        let (out, used) = decompress(&s, 1000).unwrap();
        assert_eq!(used, s.len());
        assert_eq!(&out[..34], text);
        assert_eq!(&out[34..], text);
    }

    #[test]
    fn hostile_input_is_an_error() {
        assert!(decompress(&[], 10).is_err());
        assert_eq!(
            decompress(&[18, b'A', 0x44, 0], 10),
            Err(LzoError::BadDistance)
        );
        assert!(decompress(&[0x00, 0x00, 0x00], 10).is_err());
        let mut r = 0x1234_5678u32;
        for _ in 0..2000 {
            let v: Vec<u8> = (0..64)
                .map(|_| {
                    r ^= r << 13;
                    r ^= r >> 17;
                    r ^= r << 5;
                    r as u8
                })
                .collect();
            let _ = decompress(&v, 4096);
        }
    }
}
