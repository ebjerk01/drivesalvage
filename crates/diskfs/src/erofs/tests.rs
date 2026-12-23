// SPDX-License-Identifier: GPL-3.0-or-later
//! EROFS reader tests on generated images (layout as documented; the
//! oracle tests against mkfs.erofs are in tests/android_oracle.rs).

use super::*;
use drivesalvage_discfs::BadRanges;
use std::io::Cursor;

const BS: usize = 4096;

fn put16(v: &mut [u8], o: usize, x: u16) {
    v[o..o + 2].copy_from_slice(&x.to_le_bytes());
}
fn put32(v: &mut [u8], o: usize, x: u32) {
    v[o..o + 4].copy_from_slice(&x.to_le_bytes());
}

fn dir_bytes(ents: &[(&str, u64, u8)]) -> Vec<u8> {
    let mut v = vec![0u8; ents.len() * 12];
    let mut names = Vec::new();
    for (i, (n, nid, ft)) in ents.iter().enumerate() {
        v[i * 12..i * 12 + 8].copy_from_slice(&nid.to_le_bytes());
        put16(&mut v, i * 12 + 8, (ents.len() * 12 + names.len()) as u16);
        v[i * 12 + 10] = *ft;
        names.extend_from_slice(n.as_bytes());
    }
    v.extend(names);
    v
}

/// Compact inode at nid with layout, mode, size, raw; inline bytes after.
fn inode_at(img: &mut [u8], nid: u64, layout: u16, mode: u16, size: u32, raw: u32, inline: &[u8]) {
    let a = BS + nid as usize * 32;
    put16(img, a, layout << 1);
    put16(img, a + 4, mode);
    put16(img, a + 6, 1);
    put32(img, a + 8, size);
    put32(img, a + 16, raw);
    img[a + 32..a + 32 + inline.len()].copy_from_slice(inline);
}

/// root (nid 0) with hello.txt (inline), big.bin (plain, block 3),
/// link -> hello.txt, sub/ (nid 12) holding chunk.bin (chunk-based).
pub(super) fn sample() -> (Vec<u8>, Vec<u8>) {
    let mut img = vec![0u8; 8 * BS];
    put32(&mut img, 1024, MAGIC);
    img[1024 + 12] = 12;
    put16(&mut img, 1024 + 14, 0);
    put32(&mut img, 1024 + 36, 8);
    put32(&mut img, 1024 + 40, 1);
    img[1024 + 64..1024 + 68].copy_from_slice(b"test");
    let big: Vec<u8> = (0..10_000u32).map(|i| (i * 13 % 251) as u8).collect();
    let root = dir_bytes(&[
        (".", 0, 2),
        ("..", 0, 2),
        ("big.bin", 8, 1),
        ("hello.txt", 6, 1),
        ("link", 10, 7),
        ("sub", 12, 2),
    ]);
    assert!(32 + root.len() <= 6 * 32);
    inode_at(
        &mut img,
        0,
        FLAT_INLINE,
        0o040755,
        root.len() as u32,
        0,
        &root,
    );
    inode_at(&mut img, 6, FLAT_INLINE, 0o100644, 13, 0, b"Hello, EROFS!");
    inode_at(&mut img, 8, FLAT_PLAIN, 0o100644, big.len() as u32, 3, b"");
    img[3 * BS..3 * BS + big.len()].copy_from_slice(&big);
    inode_at(&mut img, 10, FLAT_INLINE, 0o120777, 9, 0, b"hello.txt");
    let sub = dir_bytes(&[(".", 12, 2), ("..", 0, 2), ("chunk.bin", 16, 1)]);
    inode_at(
        &mut img,
        12,
        FLAT_INLINE,
        0o040755,
        sub.len() as u32,
        0,
        &sub,
    );
    // chunk.bin: 3 chunks of one block (blockmap), the middle one a hole.
    let mut map = Vec::new();
    for b in [6u32, u32::MAX, 7] {
        map.extend_from_slice(&b.to_le_bytes());
    }
    inode_at(
        &mut img,
        16,
        CHUNK_BASED,
        0o100644,
        (2 * BS + 100) as u32,
        0,
        &map,
    );
    img[6 * BS..7 * BS].fill(b'A');
    img[7 * BS..7 * BS + 100].fill(b'B');
    (img, big)
}

fn open(v: Vec<u8>, bad: BadRanges) -> DiscImage<Cursor<Vec<u8>>> {
    DiscImage::new(Cursor::new(v), 0, bad).unwrap()
}

#[test]
fn lists_and_reads_generated_image() {
    let (v, big) = sample();
    let mut img = open(v, BadRanges::new());
    assert!(probe(&mut img));
    let r = analyze(&mut img, FsOptions::default());
    assert!(r.issues.is_empty(), "{:?}", r.issues);
    assert_eq!(r.label.as_deref(), Some("test"));
    let paths: Vec<&str> = r.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["/big.bin", "/hello.txt", "/link", "/sub", "/sub/chunk.bin"]
    );
    let data = |img: &mut DiscImage<Cursor<Vec<u8>>>, p: &str| {
        let e = r.entries.iter().find(|e| e.path == p).unwrap();
        drivesalvage_discfs::read_entry_data(img, e, 1 << 20).unwrap()
    };
    assert_eq!(data(&mut img, "/hello.txt"), b"Hello, EROFS!");
    assert_eq!(data(&mut img, "/big.bin"), big);
    let c = data(&mut img, "/sub/chunk.bin");
    assert_eq!(c.len(), 2 * BS + 100);
    assert!(c[..BS].iter().all(|&b| b == b'A'));
    assert!(c[BS..2 * BS].iter().all(|&b| b == 0));
    assert!(c[2 * BS..].iter().all(|&b| b == b'B'));
    let l = r.entries.iter().find(|e| e.path == "/link").unwrap();
    assert_eq!(l.notes, vec!["symlink to hello.txt"]);
}

#[test]
fn damage_is_reported_per_file() {
    let (v, _) = sample();
    let bad = BadRanges::from_ranges([ByteRange::new(3 * 4096 + 100, 3 * 4096 + 200)]);
    let mut img = open(v, bad);
    let r = analyze(&mut img, FsOptions::default());
    let e = r.entries.iter().find(|e| e.path == "/big.bin").unwrap();
    match &e.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => {
            assert_eq!(bad_byte_ranges, &[ByteRange::new(100, 200)])
        }
        s => panic!("{s:?}"),
    }
    assert_eq!(r.summary.intact_files, 2);
}

#[test]
fn fuzz_never_panics() {
    let (v, _) = sample();
    let mut seed = 0x9E37_79B9u32;
    for i in 0..3000 {
        let mut b = v.clone();
        for _ in 0..1 + i % 4 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            // Hit the superblock and the metadata block mostly.
            let p = if seed.is_multiple_of(4) {
                1024 + (seed as usize >> 4) % 128
            } else {
                BS + (seed as usize >> 4) % 700
            };
            b[p] = (seed >> 24) as u8;
        }
        let mut img = open(b, BadRanges::new());
        let r = analyze(&mut img, FsOptions::default());
        for mut e in r.entries.into_iter().take(20) {
            let _ = materialize(&mut img, &mut e);
        }
    }
}
