// SPDX-License-Identifier: GPL-3.0-or-later
//! Generated test images (for this crate's tests and the CLI's): a GPT
//! disk, a sparse image of any bytes, an Android backup. Layouts as the
//! modules document them; nothing here comes from a real device.
//!
//! Provenance: original code (GPT layout from the UEFI specification 2.10
//! chapter 5; the others as cited in their modules).

use drivesalvage_diskfs::partition::crc32;

/// A GPT disk of `total` 512-byte sectors with partitions
/// `(first LBA, last LBA inclusive, name)`, all of the Linux data type.
pub fn gpt_disk(total: u64, parts: &[(u64, u64, &str)]) -> Vec<u8> {
    let mut d = vec![0u8; total as usize * 512];
    // Protective MBR.
    d[446 + 4] = 0xEE;
    d[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    d[446 + 12..446 + 16].copy_from_slice(&((total - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    let linux: [u8; 16] = [
        0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D,
        0xE4,
    ];
    let mut arr = vec![0u8; 128 * 128];
    for (i, (first, last, name)) in parts.iter().enumerate() {
        let e = &mut arr[i * 128..(i + 1) * 128];
        e[0..16].copy_from_slice(&linux);
        e[16..32].copy_from_slice(&[(i + 1) as u8; 16]);
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (k, u) in name.encode_utf16().enumerate() {
            e[56 + 2 * k..58 + 2 * k].copy_from_slice(&u.to_le_bytes());
        }
    }
    let acrc = crc32(&arr);
    let header = |my: u64, alt: u64, entries: u64| {
        let mut h = vec![0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alt.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(total - 34).to_le_bytes());
        h[56..72].copy_from_slice(&[0xAB; 16]);
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&acrc.to_le_bytes());
        let c = crc32(&h[..92]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        h
    };
    let last = total - 1;
    d[512..1024].copy_from_slice(&header(1, last, 2));
    d[1024..1024 + arr.len()].copy_from_slice(&arr);
    let bk = ((last - 32) * 512) as usize;
    d[bk..bk + arr.len()].copy_from_slice(&arr);
    d[(last * 512) as usize..].copy_from_slice(&header(last, 1, last - 32));
    d
}

/// `data` (padded to 4096-byte blocks) as a sparse image: zero blocks as
/// don't-care chunks, runs of other blocks as raw chunks, a block of one
/// repeated 4-byte pattern as a fill chunk.
pub fn sparse(data: &[u8]) -> Vec<u8> {
    let bs = 4096usize;
    let blocks = data.len().div_ceil(bs);
    let mut padded = data.to_vec();
    padded.resize(blocks * bs, 0);
    #[derive(PartialEq)]
    enum K {
        Raw,
        Zero,
        Fill([u8; 4]),
    }
    let kind = |b: &[u8]| {
        if b.iter().all(|&x| x == 0) {
            K::Zero
        } else if b.chunks(4).all(|c| c == &b[..4]) {
            K::Fill([b[0], b[1], b[2], b[3]])
        } else {
            K::Raw
        }
    };
    let mut chunks: Vec<(K, usize, usize)> = Vec::new();
    for i in 0..blocks {
        let k = kind(&padded[i * bs..(i + 1) * bs]);
        match chunks.last_mut() {
            Some((lk, _, n)) if *lk == k => *n += 1,
            _ => chunks.push((k, i, 1)),
        }
    }
    let mut v = Vec::new();
    v.extend_from_slice(&crate::sparse::MAGIC.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(&28u16.to_le_bytes());
    v.extend_from_slice(&12u16.to_le_bytes());
    v.extend_from_slice(&(bs as u32).to_le_bytes());
    v.extend_from_slice(&(blocks as u32).to_le_bytes());
    v.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    for (k, start, n) in &chunks {
        let (t, payload): (u16, Vec<u8>) = match k {
            K::Raw => (0xCAC1, padded[start * bs..(start + n) * bs].to_vec()),
            K::Fill(p) => (0xCAC2, p.to_vec()),
            K::Zero => (0xCAC3, Vec::new()),
        };
        v.extend_from_slice(&t.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&(*n as u32).to_le_bytes());
        v.extend_from_slice(&(12 + payload.len() as u32).to_le_bytes());
        v.extend_from_slice(&payload);
    }
    v
}

/// An Android backup of a tar archive.
pub fn backup(tar: &[u8], compressed: bool) -> Vec<u8> {
    use std::io::Write;
    let mut v = format!("ANDROID BACKUP\n5\n{}\nnone\n", u8::from(compressed)).into_bytes();
    if compressed {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        let _ = e.write_all(tar);
        v.extend(e.finish().unwrap_or_default());
    } else {
        v.extend_from_slice(tar);
    }
    v
}

/// `data` gzip-compressed (a ramdisk as boot images carry it).
pub fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(data).expect("in memory");
    e.finish().expect("in memory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{expand, open_partition, Layer};
    use drivesalvage_discfs::BadRanges;
    use std::io::Cursor;

    #[test]
    fn sparse_round_trip_and_gpt_names() {
        let mut data = vec![0u8; 64 * 4096];
        data[5000] = 1;
        data[20 * 4096..21 * 4096].copy_from_slice(&[7, 8, 9, 10].repeat(1024));
        let s = sparse(&data);
        let l = Layer::new(Box::new(Cursor::new(s)), BadRanges::new()).unwrap();
        let (mut l, info) = expand(l).unwrap();
        let info = info.unwrap();
        assert_eq!(info.fill_chunks, 1);
        assert_eq!(l.peek(0, data.len()).unwrap(), data);
        let d = gpt_disk(4096, &[(2048, 2099, "boot_a"), (2100, 2199, "boot_b")]);
        let l = Layer::new(Box::new(Cursor::new(d)), BadRanges::new()).unwrap();
        let p = open_partition(l, "boot_b", 0).unwrap();
        assert_eq!(p.len, 100 * 512);
    }
}
