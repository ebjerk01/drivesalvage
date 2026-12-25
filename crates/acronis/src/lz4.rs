// SPDX-License-Identifier: GPL-3.0-or-later
//! LZ4 block decoding, from the public LZ4 Block Format Description
//! (github.com/lz4/lz4, doc/lz4_Block_format.md), and the chained form the
//! `.tibx` tree pages use: blocks of `{u32 stored, u32 decoded, block}`
//! (big-endian), each able to refer back into the output of the blocks before
//! it. Original code; bounded by the declared sizes, never panics.
//!
//! Provenance: the LZ4 Block Format Description named above; the chained form from our own samples.

use crate::util::be;

/// Decode one LZ4 block from `src`, appending to `out` (earlier bytes of
/// `out` are the dictionary). At most `max` bytes are appended.
pub fn decode_block(src: &[u8], out: &mut Vec<u8>, max: usize) -> Result<(), String> {
    let limit = out.len().saturating_add(max);
    let mut i = 0usize;
    let byte = |i: &mut usize| -> Result<u8, String> {
        let b = *src.get(*i).ok_or("LZ4 block ends early")?;
        *i += 1;
        Ok(b)
    };
    while i < src.len() {
        let token = byte(&mut i)?;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            loop {
                let x = byte(&mut i)?;
                lit = lit
                    .checked_add(usize::from(x))
                    .ok_or("LZ4 length overflow")?;
                if x != 255 {
                    break;
                }
            }
        }
        let end = i.checked_add(lit).ok_or("LZ4 length overflow")?;
        let s = src.get(i..end).ok_or("LZ4 literals run past the block")?;
        if out.len() + s.len() > limit {
            return Err("LZ4 block decodes to more than declared".into());
        }
        out.extend_from_slice(s);
        i = end;
        if i >= src.len() {
            break;
        }
        let lo = byte(&mut i)?;
        let hi = byte(&mut i)?;
        let off = usize::from(lo) | (usize::from(hi) << 8);
        if off == 0 || off > out.len() {
            return Err("LZ4 match offset out of range".into());
        }
        let mut len = usize::from(token & 15);
        if len == 15 {
            loop {
                let x = byte(&mut i)?;
                len = len
                    .checked_add(usize::from(x))
                    .ok_or("LZ4 length overflow")?;
                if x != 255 {
                    break;
                }
            }
        }
        len += 4;
        if out.len() + len > limit {
            return Err("LZ4 block decodes to more than declared".into());
        }
        let start = out.len() - off;
        if off >= len {
            out.extend_from_within(start..start + len);
        } else {
            for k in 0..len {
                let b = out[start + k];
                out.push(b);
            }
        }
    }
    Ok(())
}

/// Decode a chain of `{u32 stored, u32 decoded, LZ4 block}` blocks into
/// exactly `declared` bytes.
pub fn decode_chained(src: &[u8], declared: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(declared.min(1 << 24));
    let mut i = 0usize;
    while out.len() < declared {
        let stored = be(src, i, 4).ok_or("LZ4 chain ends early")? as usize;
        let dec = be(src, i + 4, 4).ok_or("LZ4 chain ends early")? as usize;
        i += 8;
        if dec == 0 || dec > declared - out.len() {
            return Err(format!(
                "LZ4 chain block of {dec} bytes does not fit the declared {declared}"
            ));
        }
        let end = i.checked_add(stored).ok_or("LZ4 chain overflow")?;
        let blk = src
            .get(i..end)
            .ok_or("LZ4 chain block runs past the data")?;
        let before = out.len();
        decode_block(blk, &mut out, dec)?;
        if out.len() - before != dec {
            return Err(format!(
                "LZ4 chain block decoded to {} bytes, {dec} declared",
                out.len() - before
            ));
        }
        i = end;
    }
    Ok(out)
}

/// Literal-only LZ4 block of `data` (a valid block any decoder reads); for
/// synthetic test archives.
#[cfg(test)]
pub(crate) fn encode_literals(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let n = data.len();
    if n >= 15 {
        v.push(0xF0);
        let mut r = n - 15;
        while r >= 255 {
            v.push(255);
            r -= 255;
        }
        v.push(r as u8);
    } else {
        v.push((n as u8) << 4);
    }
    v.extend_from_slice(data);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_matches() {
        // "abcd", a match of 8 at offset 4 (overlapping copy), then a last
        // literals-only sequence "z".
        let b = [0x44, b'a', b'b', b'c', b'd', 4, 0, 0x10, b'z'];
        let mut out = Vec::new();
        decode_block(&b, &mut out, 100).unwrap();
        assert_eq!(out, b"abcdabcdabcdz");
        let mut small = Vec::new();
        assert!(decode_block(&b, &mut small, 5).is_err());
    }

    #[test]
    fn chained_uses_previous_output() {
        let mut src = Vec::new();
        let a = encode_literals(b"hello world, ");
        src.extend_from_slice(&(a.len() as u32).to_be_bytes());
        src.extend_from_slice(&13u32.to_be_bytes());
        src.extend_from_slice(&a);
        // Second block: a match of 5 at offset 13 ("hello") then literal "!".
        let b = [0x11, b'X', 14, 0, 0x10, b'!'];
        src.extend_from_slice(&(b.len() as u32).to_be_bytes());
        src.extend_from_slice(&7u32.to_be_bytes());
        src.extend_from_slice(&b);
        let out = decode_chained(&src, 20).unwrap();
        assert_eq!(out, b"hello world, Xhello!");
    }

    #[test]
    fn hostile_blocks_fail_cleanly() {
        let mut rng = 0x1234_5678_9abc_def1u64;
        for len in 0..200usize {
            let mut v = vec![0u8; len];
            for x in v.iter_mut() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                *x = rng as u8;
            }
            let mut out = Vec::new();
            let _ = decode_block(&v, &mut out, 4096);
            assert!(out.len() <= 4096);
            let _ = decode_chained(&v, 1000);
        }
        assert!(decode_chained(&[0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff, 0], 10).is_err());
    }
}
