// SPDX-License-Identifier: GPL-3.0-or-later
//! Decompression of btrfs extents: zlib, LZO (in btrfs' segment framing)
//! and zstd.
//!
//! Provenance: the compression type numbers (1 zlib, 2 LZO, 3 zstd) are
//! from the btrfs documentation ("On-disk Format" EXTENT_DATA, "Compression").
//! The LZO framing was learned by observing extents written by
//! `mkfs.btrfs --compress lzo` (btrfs-progs 6.17) and by the kernel: a
//! little-endian u32 with the total compressed length, then segments, each a
//! little-endian u32 length and one LZO1X stream that expands to at most one
//! sector; a segment header never straddles a sector boundary (the rest of
//! the sector is padding). zlib uses `miniz_oxide`, zstd `ruzstd` (both pure
//! Rust, MIT/Apache-2.0 and MIT).

use std::io::Read;

use crate::lzo;

pub(crate) const COMPRESS_NONE: u8 = 0;
pub(crate) const COMPRESS_ZLIB: u8 = 1;
pub(crate) const COMPRESS_LZO: u8 = 2;
pub(crate) const COMPRESS_ZSTD: u8 = 3;

/// Name of a compression type.
pub(crate) fn name(c: u8) -> String {
    match c {
        COMPRESS_NONE => "none".into(),
        COMPRESS_ZLIB => "zlib".into(),
        COMPRESS_LZO => "lzo".into(),
        COMPRESS_ZSTD => "zstd".into(),
        x => format!("unknown ({x})"),
    }
}

/// Decompress `src` (compression `c`) into at most `max` bytes. `sector`
/// is the file system's sector size (for the LZO framing).
pub(crate) fn decompress(c: u8, src: &[u8], max: usize, sector: usize) -> Result<Vec<u8>, String> {
    match c {
        COMPRESS_ZLIB => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, max)
            .map_err(|e| format!("zlib: {:?}", e.status)),
        COMPRESS_LZO => lzo_btrfs(src, max, sector),
        COMPRESS_ZSTD => zstd(src, max),
        x => Err(format!("unknown compression type {x}")),
    }
}

fn lzo_btrfs(src: &[u8], max: usize, sector: usize) -> Result<Vec<u8>, String> {
    let rd = |p: usize| -> Option<usize> {
        src.get(p..p + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
    };
    let total = rd(0).ok_or("lzo: no header")?;
    if total > src.len() || total < 4 {
        return Err(format!(
            "lzo: header says {total} bytes, the extent has {}",
            src.len()
        ));
    }
    let sector = sector.max(512);
    let mut out = Vec::with_capacity(max.min(1 << 20));
    let mut p = 4usize;
    while p < total && out.len() < max {
        // A segment header does not straddle a sector boundary.
        let left = sector - p % sector;
        if left < 4 {
            p += left;
            if p >= total {
                break;
            }
        }
        let n = rd(p).ok_or("lzo: truncated segment header")?;
        p += 4;
        if n == 0 || p + n > total {
            return Err(format!("lzo: bad segment length {n} at byte {}", p - 4));
        }
        let want = (max - out.len()).min(sector);
        let (seg, _) = lzo::decompress(&src[p..p + n], want)
            .map_err(|e| format!("lzo segment at byte {}: {e}", p - 4))?;
        out.extend_from_slice(&seg);
        p += n;
    }
    Ok(out)
}

fn zstd(src: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let mut src = src;
    let mut d =
        ruzstd::decoding::StreamingDecoder::new(&mut src).map_err(|e| format!("zstd: {e}"))?;
    let mut out = Vec::with_capacity(max.min(1 << 20));
    let mut buf = [0u8; 16384];
    loop {
        let n = d.read(&mut buf).map_err(|e| format!("zstd: {e}"))?;
        if n == 0 {
            break;
        }
        let take = n.min(max - out.len());
        out.extend_from_slice(&buf[..take]);
        if out.len() >= max {
            break;
        }
    }
    Ok(out)
}
