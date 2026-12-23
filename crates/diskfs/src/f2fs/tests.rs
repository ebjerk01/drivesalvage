// SPDX-License-Identifier: GPL-3.0-or-later
//! F2FS reader tests on a generated image (tiny segments of 4 blocks; the
//! oracle tests against mkfs.f2fs and the kernel are in
//! tests/android_oracle.rs).

use super::*;
use drivesalvage_discfs::{BadRanges, ByteRange, Status};
use std::io::Cursor;

const B: usize = 4096;

fn put16(v: &mut [u8], o: usize, x: u16) {
    v[o..o + 2].copy_from_slice(&x.to_le_bytes());
}
fn put32(v: &mut [u8], o: usize, x: u32) {
    v[o..o + 4].copy_from_slice(&x.to_le_bytes());
}
fn put64(v: &mut [u8], o: usize, x: u64) {
    v[o..o + 8].copy_from_slice(&x.to_le_bytes());
}

fn inode(img: &mut [u8], blk: usize, nid: u32, mode: u16, inline: u8, size: u64) -> usize {
    let a = blk * B;
    put16(img, a, mode);
    img[a + 3] = inline;
    put64(img, a + 16, size);
    put64(img, a + 48, 1_700_000_000);
    put32(img, a + 4072, nid);
    put32(img, a + 4076, nid);
    a
}

fn dent(
    bitmap: &mut [u8],
    dents: &mut [u8],
    names: &mut [u8],
    slot: usize,
    name: &str,
    ino: u32,
    ft: u8,
) {
    let n = name.len().div_ceil(8);
    for s in slot..slot + n {
        bitmap[s / 8] |= 1 << (s % 8);
    }
    put32(dents, slot * 11 + 4, ino);
    put16(dents, slot * 11 + 8, name.len() as u16);
    dents[slot * 11 + 10] = ft;
    names[slot * 8..slot * 8 + name.len()].copy_from_slice(name.as_bytes());
}

/// Root (nid 3, inline dentries): small.txt (nid 4, inline data),
/// blocks.bin (nid 5, two data blocks and a hole), dir (nid 6, one dentry
/// block) holding a-rather-long-file-name.txt (nid 7, inline).
pub(super) fn sample() -> (Vec<u8>, Vec<u8>) {
    let mut img = vec![0u8; 32 * B];
    let s = 1024;
    put32(&mut img, s, MAGIC);
    put32(&mut img, s + 16, 12);
    put32(&mut img, s + 20, 2);
    put64(&mut img, s + 36, 32);
    put32(&mut img, s + 60, 2);
    put32(&mut img, s + 76, 2);
    put32(&mut img, s + 84, 10);
    put32(&mut img, s + 96, 3);
    for (i, c) in "droid".encode_utf16().enumerate() {
        put16(&mut img, s + 124 + 2 * i, c);
    }
    // Checkpoint pack 1: blocks 2 (cp), 3 (summary), 4 (cp copy).
    for blk in [2usize, 4] {
        let a = blk * B;
        put64(&mut img, a, 7);
        put32(&mut img, a + 132, 0x1 | 0x4);
        put32(&mut img, a + 136, 3);
        put32(&mut img, a + 140, 1);
        put32(&mut img, a + 160, 1);
        put32(&mut img, a + 164, 4092);
        let c = crc32_raw(MAGIC, &img[a..a + 4092]);
        put32(&mut img, a + 4092, c);
    }
    // NAT block (copy A of segment 0) at block 10.
    for (nid, blk) in [(3u32, 20u32), (4, 21), (5, 22), (6, 23), (7, 24)] {
        let o = 10 * B + nid as usize * 9;
        put32(&mut img, o + 1, nid);
        put32(&mut img, o + 5, blk);
    }
    // Root: inline dentries (no inline xattr): 192 slots.
    let a = inode(&mut img, 20, 3, 0o040755, INLINE_DENTRY, 4096);
    {
        let area = &mut img[a + 364..a + 364 + 3688];
        let (bm, rest) = area.split_at_mut(24);
        let (_, rest) = rest.split_at_mut(16);
        let (dents, names) = rest.split_at_mut(192 * 11);
        dent(bm, dents, names, 0, "small.txt", 4, 1);
        dent(bm, dents, names, 2, "blocks.bin", 5, 1);
        dent(bm, dents, names, 4, "dir", 6, 2);
    }
    let a = inode(&mut img, 21, 4, 0o100644, INLINE_DATA, 5);
    img[a + 364..a + 369].copy_from_slice(b"tiny!");
    let data: Vec<u8> = (0..(2 * B + 300)).map(|i| (i % 241) as u8).collect();
    let a = inode(&mut img, 22, 5, 0o100644, 0, (3 * B + 300) as u64);
    put32(&mut img, a + 360, 25);
    put32(&mut img, a + 364, 0); // hole
    put32(&mut img, a + 368, 26);
    put32(&mut img, a + 372, 27);
    img[25 * B..26 * B].copy_from_slice(&data[..B]);
    img[26 * B..27 * B].copy_from_slice(&data[B..2 * B]);
    img[27 * B..27 * B + 300].copy_from_slice(&data[2 * B..]);
    let a = inode(&mut img, 23, 6, 0o040755, 0, 4096);
    put32(&mut img, a + 360, 28);
    {
        let blk = &mut img[28 * B..29 * B];
        let (bm, rest) = blk.split_at_mut(27);
        let (_, rest) = rest.split_at_mut(3);
        let (dents, rest) = rest.split_at_mut(2354);
        let names = &mut rest[..1712];
        dent(bm, dents, names, 0, "a-rather-long-file-name.txt", 7, 1);
    }
    let a = inode(&mut img, 24, 7, 0o100600, INLINE_DATA, 3);
    img[a + 364..a + 367].copy_from_slice(b"abc");
    let mut expect = data[..B].to_vec();
    expect.extend(vec![0u8; B]);
    expect.extend_from_slice(&data[B..]);
    (img, expect)
}

fn open(v: Vec<u8>, bad: BadRanges) -> DiscImage<Cursor<Vec<u8>>> {
    DiscImage::new(Cursor::new(v), 0, bad).unwrap()
}

#[test]
fn lists_and_reads_generated_image() {
    let (v, expect) = sample();
    let mut img = open(v, BadRanges::new());
    assert!(probe(&mut img));
    let r = analyze(&mut img, FsOptions::default());
    assert_eq!(r.label.as_deref(), Some("droid"));
    let paths: Vec<&str> = r.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/small.txt",
            "/blocks.bin",
            "/dir",
            "/dir/a-rather-long-file-name.txt"
        ],
        "{:?}",
        r.issues
    );
    let data = |img: &mut DiscImage<Cursor<Vec<u8>>>, p: &str| {
        let e = r.entries.iter().find(|e| e.path == p).unwrap();
        drivesalvage_discfs::read_entry_data(img, e, 1 << 20).unwrap()
    };
    assert_eq!(data(&mut img, "/small.txt"), b"tiny!");
    assert_eq!(data(&mut img, "/blocks.bin"), expect);
    assert_eq!(data(&mut img, "/dir/a-rather-long-file-name.txt"), b"abc");
    assert_eq!(r.details["checkpoint"], "pack 1 version 7");
}

#[test]
fn damaged_data_block_is_reported() {
    let (v, _) = sample();
    let mut img = open(
        v,
        BadRanges::from_ranges([ByteRange::new(26 * 4096, 26 * 4096 + 10)]),
    );
    let r = analyze(&mut img, FsOptions::default());
    let e = r.entries.iter().find(|e| e.path == "/blocks.bin").unwrap();
    match &e.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => {
            assert_eq!(bad_byte_ranges, &[ByteRange::new(2 * 4096, 2 * 4096 + 10)])
        }
        s => panic!("{s:?}"),
    }
}

#[test]
fn encrypted_inode_is_reported_not_read() {
    let (mut v, _) = sample();
    v[22 * 4096 + 2] = FADVISE_ENCRYPT;
    let mut img = open(v, BadRanges::new());
    let r = analyze(&mut img, FsOptions::default());
    let e = r.entries.iter().find(|e| e.path == "/blocks.bin").unwrap();
    assert!(e.is_unknown());
    assert!(r.details["encrypted"].starts_with("1 files"));
}

#[test]
fn fuzz_never_panics() {
    let (v, _) = sample();
    let hot = [1024usize, 2 * B, 10 * B, 20 * B, 22 * B, 23 * B, 28 * B];
    let mut seed = 0xDEAD_BEEFu32;
    for i in 0..3000 {
        let mut b = v.clone();
        for _ in 0..1 + i % 3 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let base = hot[seed as usize % hot.len()];
            let p = base + (seed as usize >> 8) % 512;
            b[p] = (seed >> 3) as u8;
        }
        let mut img = open(b, BadRanges::new());
        let _ = analyze(&mut img, FsOptions::default());
    }
}
