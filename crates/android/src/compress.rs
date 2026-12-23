// SPDX-License-Identifier: GPL-3.0-or-later
//! Recognising and unpacking the compressed blobs of boot images (kernels,
//! ramdisks): gzip, the LZ4 legacy frame, and the MediaTek 512-byte
//! wrapper header.
//!
//! Provenance: magic numbers from the public format specifications (RFC
//! 1952 gzip, the LZ4 frame format description in the lz4 project's
//! public `doc/lz4_Frame_format.md` including its "legacy frame" section:
//! magic 0x184C2102, blocks of at most 8 MiB each preceded by a 4-byte
//! little-endian compressed size; XZ, Zstandard RFC 8878, bzip2 "BZh",
//! the Devicetree Specification v0.4 header, the arm64 kernel "booting"
//! document's Image header magic `ARM\x64` at byte 56, and the ARM zImage
//! magic 0x016F2818 at byte 36). The MediaTek wrapper (512-byte header,
//! magic 0x58881688 little-endian, payload size at byte 4, name at byte 8)
//! from public write-ups of MediaTek boot images, confirmed on generated
//! data only. Decompression through the `flate2` and `lz4_flex` crates.

use std::io::Read;

use crate::bytes::{be32, cstr, le32};

/// LZ4 legacy frame magic.
pub const LZ4_LEGACY: u32 = 0x184C_2102;
/// MediaTek wrapper magic.
pub const MTK_MAGIC: u32 = 0x5888_1688;
/// Largest output of one decompression (guards against bombs).
pub const MAX_OUT: u64 = 1 << 30;

/// What a blob looks like, from its first bytes.
pub fn format_of(b: &[u8]) -> &'static str {
    if b.len() >= 2 && b[0] == 0x1f && b[1] == 0x8b {
        "gzip"
    } else if le32(b, 0) == LZ4_LEGACY {
        "lz4-legacy"
    } else if le32(b, 0) == 0x184D_2204 {
        "lz4-frame"
    } else if b.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0]) {
        "xz"
    } else if le32(b, 0) == 0xFD2F_B528 {
        "zstd"
    } else if b.starts_with(b"BZh") {
        "bzip2"
    } else if b.len() >= 3 && b[0] == 0x5D && b[1] == 0 && b[2] == 0 {
        "lzma"
    } else if b.starts_with(b"070701") || b.starts_with(b"070702") {
        "cpio"
    } else if be32(b, 0) == 0xD00D_FEED {
        "dtb"
    } else if be32(b, 0) == 0xD7B7_AB1E {
        "dtbo-table"
    } else if b.get(56..60) == Some(b"ARM\x64") {
        "arm64-image"
    } else if le32(b, 36) == 0x016F_2818 {
        "arm-zimage"
    } else if b.starts_with(b"\x7fELF") {
        "elf"
    } else if le32(b, 0) == MTK_MAGIC {
        "mtk-wrapped"
    } else if b.starts_with(b"AVB0") {
        "vbmeta"
    } else if b.iter().take(512).all(|&x| x == 0) && !b.is_empty() {
        "zeros"
    } else {
        "unknown"
    }
}

/// A MediaTek wrapper header: (name, payload size), when `b` starts with one.
pub fn mtk_header(b: &[u8]) -> Option<(String, u32)> {
    (le32(b, 0) == MTK_MAGIC && b.len() >= 512).then(|| (cstr(b, 8, 32), le32(b, 4)))
}

/// Decode an LZ4 legacy frame (possibly several concatenated).
pub fn lz4_legacy(b: &[u8], max: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut p = 0usize;
    let mut first = true;
    while p + 4 <= b.len() {
        let v = le32(b, p);
        if v == LZ4_LEGACY {
            p += 4;
            first = false;
            continue;
        }
        if first {
            return Err("not an LZ4 legacy frame".into());
        }
        let n = v as usize;
        // A block holds at most 8 MiB of output, so its compressed size is
        // bounded too; anything larger is trailing data.
        if n == 0 || n > (8 << 20) + (8 << 20) / 255 + 16 || p + 4 + n > b.len() {
            break;
        }
        let block = &b[p + 4..p + 4 + n];
        let mut tmp = vec![0u8; 8 << 20];
        let k = lz4_flex::block::decompress_into(block, &mut tmp)
            .map_err(|e| format!("LZ4 block at byte {p}: {e}"))?;
        if out.len() as u64 + k as u64 > max {
            return Err(format!("more than {max} bytes of output"));
        }
        out.extend_from_slice(&tmp[..k]);
        p += 4 + n;
    }
    Ok(out)
}

/// Decompress a gzip, LZ4-legacy or plain blob (MediaTek wrapper removed
/// first). Returns the format and the bytes; other formats are an error.
pub fn unpack(b: &[u8], max: u64) -> Result<(&'static str, Vec<u8>), String> {
    let b = match mtk_header(b) {
        Some((_, n)) => &b[512..(512 + n as usize).min(b.len())],
        None => b,
    };
    match format_of(b) {
        "gzip" => {
            let mut out = Vec::new();
            flate2::read::MultiGzDecoder::new(b)
                .take(max + 1)
                .read_to_end(&mut out)
                .map_err(|e| format!("gzip: {e}"))?;
            if out.len() as u64 > max {
                return Err(format!("more than {max} bytes of output"));
            }
            Ok(("gzip", out))
        }
        "lz4-legacy" => Ok(("lz4-legacy", lz4_legacy(b, max)?)),
        "cpio" => Ok(("none", b.to_vec())),
        f @ ("xz" | "zstd" | "bzip2" | "lzma" | "lz4-frame") => {
            Err(format!("{f} compression is recognised but not unpacked"))
        }
        f => Err(format!("not a compressed archive ({f})")),
    }
}

/// The `Linux version ...` banner in a kernel (searched in the first
/// `limit` bytes, after decompressing gzip/LZ4 kernels).
pub fn linux_banner(b: &[u8], limit: usize) -> Option<String> {
    let un;
    let data = match unpack(b, 256 << 20) {
        Ok((_, v)) => {
            un = v;
            &un[..]
        }
        Err(_) => b,
    };
    let data = &data[..data.len().min(limit)];
    let pat = b"Linux version ";
    let i = data.windows(pat.len()).position(|w| w == pat)?;
    let end = data[i..]
        .iter()
        .position(|&c| c == 0 || c == b'\n')
        .map_or(data.len(), |e| i + e)
        .min(i + 300);
    Some(String::from_utf8_lossy(&data[i..end]).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz4_legacy_round_trip() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 97) as u8).collect();
        let c = lz4_flex::block::compress(&data);
        let mut f = LZ4_LEGACY.to_le_bytes().to_vec();
        f.extend_from_slice(&(c.len() as u32).to_le_bytes());
        f.extend_from_slice(&c);
        assert_eq!(format_of(&f), "lz4-legacy");
        let (fmt, out) = unpack(&f, MAX_OUT).unwrap();
        assert_eq!(fmt, "lz4-legacy");
        assert_eq!(out, data);
    }

    #[test]
    fn banner_found_in_gzip_kernel() {
        let mut k = vec![0u8; 5000];
        k.extend_from_slice(b"Linux version 6.1.0-test (gen@x) #1 SMP\n");
        let mut gz = Vec::new();
        {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
            e.write_all(&k).unwrap();
            e.finish().unwrap();
        }
        assert_eq!(
            linux_banner(&gz, 1 << 20).as_deref(),
            Some("Linux version 6.1.0-test (gen@x) #1 SMP")
        );
    }

    #[test]
    fn fuzz_unpack_never_panics() {
        let mut seed = 7u32;
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 13) as u8).collect();
        let c = lz4_flex::block::compress(&data);
        let mut f = LZ4_LEGACY.to_le_bytes().to_vec();
        f.extend_from_slice(&(c.len() as u32).to_le_bytes());
        f.extend_from_slice(&c);
        for _ in 0..3000 {
            let mut v = f.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let p = seed as usize % v.len();
            v[p] ^= 1 << (seed % 8);
            v.truncate((seed >> 8) as usize % (v.len() + 1));
            let _ = unpack(&v, 1 << 24);
        }
    }
}
