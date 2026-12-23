// SPDX-License-Identifier: GPL-3.0-or-later
//! Block decompression: lzjb, lz4, gzip-1..9, zle and zstd.
//!
//! Provenance: LZJB from the public description of the algorithm (an LZ77
//! variant: a copy-map byte precedes each group of eight items; a copy item
//! is two bytes holding a 6-bit length above 3 and a 10-bit back offset;
//! Wikipedia "LZJB" and the "ZFS On-Disk Specification" section 2.5). LZ4
//! block format from the public LZ4 block format description (through
//! `lz4_flex`); gzip-N are zlib streams (RFC 1950/1951, `miniz_oxide`);
//! zstd frames (RFC 8878, `ruzstd`). The framing ZFS puts around LZ4 and zstd
//! data (a big-endian length word; for zstd also a version/level word) and
//! the ZLE run encoding (a control byte below 64 announces n+1 literal
//! bytes, otherwise n+1-64 zero bytes) were established by observation:
//! datasets with each `compression=` setting were created with OpenZFS 2.4,
//! and our output was compared with the files written into them.
//!
//! Every decoder is bounded by the logical size and never panics.

/// Name of a compression function number as recorded in block pointers.
pub fn name(code: u8) -> &'static str {
    match code {
        0 => "inherit",
        1 => "on",
        2 => "off",
        3 => "lzjb",
        4 => "empty",
        5 => "gzip-1",
        6 => "gzip-2",
        7 => "gzip-3",
        8 => "gzip-4",
        9 => "gzip-5",
        10 => "gzip-6",
        11 => "gzip-7",
        12 => "gzip-8",
        13 => "gzip-9",
        14 => "zle",
        15 => "lz4",
        16 => "zstd",
        _ => "unknown",
    }
}

/// Decompress `src` (the physical bytes) into exactly `lsize` bytes.
pub fn decompress(code: u8, src: &[u8], lsize: usize) -> Result<Vec<u8>, String> {
    let mut out = match code {
        0..=2 => src.get(..lsize.min(src.len())).unwrap_or(src).to_vec(),
        4 => Vec::new(),
        3 => lzjb(src, lsize)?,
        5..=13 => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, lsize)
            .map_err(|e| format!("gzip: {:?}", e.status))?,
        14 => zle(src, lsize, 64)?,
        15 => lz4(src, lsize)?,
        16 => zstd(src, lsize)?,
        c => return Err(format!("unknown compression {c}")),
    };
    // A stream that ends early leaves the rest as zeros.
    out.resize(lsize, 0);
    Ok(out)
}

/// LZJB.
pub fn lzjb(src: &[u8], lsize: usize) -> Result<Vec<u8>, String> {
    const MATCH_MIN: usize = 3;
    const OFFSET_MASK: usize = (1 << 10) - 1;
    let mut dst: Vec<u8> = Vec::with_capacity(lsize);
    let mut s = 0usize;
    let mut copymask: u32 = 1 << 7;
    let mut copymap = 0u8;
    while dst.len() < lsize {
        copymask <<= 1;
        if copymask == 1 << 8 {
            copymask = 1;
            copymap = *src.get(s).ok_or("lzjb: input ends early")?;
            s += 1;
        }
        if u32::from(copymap) & copymask != 0 {
            let b0 = *src.get(s).ok_or("lzjb: input ends early")? as usize;
            let b1 = *src.get(s + 1).ok_or("lzjb: input ends early")? as usize;
            s += 2;
            let mlen = (b0 >> 2) + MATCH_MIN;
            let off = ((b0 << 8) | b1) & OFFSET_MASK;
            if off == 0 || off > dst.len() {
                return Err("lzjb: copy before the start".into());
            }
            for cpy in (dst.len() - off..).take(mlen) {
                if dst.len() >= lsize {
                    break;
                }
                let b = dst[cpy];
                dst.push(b);
            }
        } else {
            let b = *src.get(s).ok_or("lzjb: input ends early")?;
            s += 1;
            dst.push(b);
        }
    }
    Ok(dst)
}

/// Zero-length encoding with run threshold `n`.
pub fn zle(src: &[u8], lsize: usize, n: usize) -> Result<Vec<u8>, String> {
    let mut dst = Vec::with_capacity(lsize);
    let mut s = 0usize;
    while dst.len() < lsize {
        let len = 1 + *src.get(s).ok_or("zle: input ends early")? as usize;
        s += 1;
        if len <= n {
            let lit = src.get(s..s + len).ok_or("zle: input ends early")?;
            s += len;
            dst.extend_from_slice(lit);
        } else {
            dst.resize(dst.len() + (len - n), 0);
        }
    }
    dst.truncate(lsize);
    Ok(dst)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// LZ4 with ZFS's 4-byte big-endian length prefix.
pub fn lz4(src: &[u8], lsize: usize) -> Result<Vec<u8>, String> {
    let n = be32(src, 0).ok_or("lz4: no length word")? as usize;
    let body = src
        .get(4..4 + n)
        .ok_or("lz4: length word beyond the block")?;
    let mut dst = vec![0u8; lsize];
    let got = lz4_flex::block::decompress_into(body, &mut dst).map_err(|e| format!("lz4: {e}"))?;
    dst.truncate(got);
    Ok(dst)
}

/// zstd with ZFS's 8-byte header (big-endian compressed length, then a
/// version/level word).
pub fn zstd(src: &[u8], lsize: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let n = be32(src, 0).ok_or("zstd: no header")? as usize;
    let body = src.get(8..8 + n).ok_or("zstd: length beyond the block")?;
    let framed;
    let input: &[u8] = if body.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        body
    } else {
        framed = [&[0x28, 0xb5, 0x2f, 0xfd][..], body].concat();
        &framed
    };
    let mut dec =
        ruzstd::decoding::StreamingDecoder::new(input).map_err(|e| format!("zstd: {e}"))?;
    let mut dst = Vec::with_capacity(lsize);
    (&mut dec)
        .take(lsize as u64)
        .read_to_end(&mut dst)
        .map_err(|e| format!("zstd: {e}"))?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lzjb_literals_and_copies() {
        // copymap 0b0000_0010: item 0 literal 'a', item 1 copy len 3+? off 1.
        // copy item: b0 = (mlen-3)<<2 | off>>8, b1 = off & 0xff.
        let src = [0b10, b'a', 2 << 2, 1];
        assert_eq!(lzjb(&src, 6).unwrap(), b"aaaaaa");
        assert!(lzjb(&[0b1, 0, 1], 4).is_err());
        assert!(lzjb(&[], 4).is_err());
    }

    #[test]
    fn zle_runs() {
        // 2 literals, then 10 zeros (64 + 10 - 1 = 73), then 1 literal.
        let src = [1, b'x', b'y', 73, 0, b'z'];
        let mut want = b"xy".to_vec();
        want.extend_from_slice(&[0; 10]);
        want.push(b'z');
        assert_eq!(zle(&src, 13, 64).unwrap(), want);
        assert!(zle(&[5, 1], 6, 64).is_err());
    }

    #[test]
    fn lz4_and_gzip_round_trip() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 37) as u8).collect();
        let c = lz4_flex::block::compress(&data);
        let mut framed = (c.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&c);
        framed.resize(framed.len() + 100, 0);
        assert_eq!(decompress(15, &framed, data.len()).unwrap(), data);
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
        assert_eq!(decompress(10, &z, data.len()).unwrap(), data);
    }

    #[test]
    fn hostile_input_never_panics() {
        let mut seed = 99u64;
        for i in 0..3000usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (seed >> 50) as usize % 600;
            let src: Vec<u8> = (0..len)
                .map(|j| (seed >> (j % 56)) as u8 ^ j as u8)
                .collect();
            for code in [3u8, 5, 14, 15, 16] {
                let _ = decompress(code, &src, 1 + i % 4096);
            }
        }
    }
}
