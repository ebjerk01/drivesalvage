// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of the FAT reader over volumes made by the test writer.

use std::io::Cursor;

use drivesalvage_discfs::{
    read_entry_data, BadRanges, ByteRange, DiscImage, EntryKind, Recovery, Status,
};

use super::testimg::{noise, FatImage};
use super::*;

fn open(data: Vec<u8>, bad: BadRanges) -> DiscImage<Cursor<Vec<u8>>> {
    DiscImage::new(Cursor::new(data), 0, bad).unwrap()
}

fn find<'a>(r: &'a FsReport, path: &str) -> &'a Entry {
    r.entries
        .iter()
        .find(|e| e.path == path)
        .unwrap_or_else(|| {
            panic!(
                "{path} not listed: {:#?}",
                r.entries.iter().map(|e| &e.path).collect::<Vec<_>>()
            )
        })
}

fn find_deleted<'a>(r: &'a FsReport, path: &str) -> &'a Entry {
    r.deleted
        .iter()
        .find(|e| e.path == path)
        .unwrap_or_else(|| {
            panic!(
                "{path} not among deleted: {:#?}",
                r.deleted.iter().map(|e| &e.path).collect::<Vec<_>>()
            )
        })
}

fn all_opts() -> FsOptions {
    FsOptions { deleted: true }
}

#[test]
fn lists_and_reads_every_fat_type() {
    for (kind, total, spc) in [
        (FsKind::Fat12, 4000, 1),
        (FsKind::Fat16, 40_000, 1),
        (FsKind::Fat32, 140_000, 1),
    ] {
        let mut f = FatImage::new(kind, total, spc);
        f.label("HOLIDAY");
        let root = f.root();
        let a = noise(1, 5000);
        let b = noise(2, 1);
        let c = noise(3, 70_000);
        f.file(root, "README.TXT", &a);
        f.file(root, "tiny", &b);
        f.file(root, "empty.dat", &[]);
        let (dcim, _) = f.mkdir(root, "DCIM");
        let (sub, _) = f.mkdir(dcim, "100 Ferien Bilder");
        f.file(sub, "Strand mit Möwe – 2024.jpg", &c);
        // A deep tree.
        let mut d = root;
        for i in 0..20 {
            d = f.mkdir(d, &format!("level{i}")).0;
        }
        f.file(d, "deep.bin", &a[..100]);
        let img = f.finish();
        let mut img = open(img, BadRanges::new());
        assert_eq!(probe_kind(&mut img), Some(kind));
        let r = analyze(&mut img, FsOptions::default());
        assert_eq!(r.kind, kind, "{:?}", r.issues);
        assert_eq!(r.label.as_deref(), Some("HOLIDAY"));
        assert_eq!(r.id.as_deref(), Some("1234-ABCD"));
        assert!(
            r.issues.iter().all(|i| i.severity < Severity::Warning),
            "{:?}",
            r.issues
        );
        for (p, want) in [
            ("/README.TXT", &a[..]),
            ("/tiny", &b[..]),
            ("/empty.dat", &[][..]),
            ("/DCIM/100 Ferien Bilder/Strand mit Möwe – 2024.jpg", &c[..]),
        ] {
            let e = find(&r, p);
            assert_eq!(e.status, Status::Intact, "{p}");
            assert_eq!(e.mtime.as_deref(), Some("2024-05-17T10:20:30"));
            assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), want, "{p}");
        }
        let deep: String = (0..20).map(|i| format!("/level{i}")).collect();
        let e = find(&r, &format!("{deep}/deep.bin"));
        assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), &a[..100]);
        assert_eq!(find(&r, "/DCIM").kind, EntryKind::Directory);
        assert_eq!(r.summary.files, 5);
        assert!(r.deleted.is_empty());
    }
}

fn probe_kind(img: &mut DiscImage<Cursor<Vec<u8>>>) -> Option<FsKind> {
    probe(img).then(|| kind(img)).flatten()
}

#[test]
fn deleted_files_come_back_and_overwritten_ones_are_rated() {
    let mut f = FatImage::new(FsKind::Fat16, 40_000, 4);
    let root = f.root();
    let a = noise(10, 9000);
    let b = noise(11, 3000);
    let c = noise(12, 20_000);
    let ha = f.file(root, "Family photo.jpg", &a);
    let hb = f.file(root, "HELLO.TXT", &b);
    let hc = f.file(root, "overwritten.mov", &c);
    f.file(root, "keep.txt", b"keep");
    f.delete(ha);
    f.delete(hb);
    f.delete(hc);
    // a (5 clusters) and b (2) are freed first: a new 7-cluster file fills
    // exactly their space.
    let new = noise(13, 7 * 2048);
    f.file(root, "NEW.BIN", &new);
    let (reserved, fs) = (f.reserved, f.fat_sectors);
    let reused = hc.first as usize + 3;
    let mut img = f.finish();
    // Something else took one cluster in the middle of c.
    for copy in 0..2 {
        let base = ((reserved + copy * fs) * 512) as usize;
        img[base + reused * 2..base + reused * 2 + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
    }
    let mut img = open(img, BadRanges::new());
    let r = analyze(&mut img, all_opts());
    assert_eq!(r.summary.files, 3);
    let gone = find_deleted(&r, "/Family photo.jpg");
    assert!(gone.deleted);
    assert_eq!(gone.recovery, Some(Recovery::Poor));
    let h = find_deleted(&r, "/_ELLO.TXT");
    assert_eq!(h.recovery, Some(Recovery::Poor));
    assert!(h.notes.iter().any(|n| n.contains("first letter")));
    let o = find_deleted(&r, "/overwritten.mov");
    assert_eq!(o.recovery, Some(Recovery::Partial), "{:?}", o.notes);
    assert!(
        o.notes.iter().any(|n| n.contains("1 of its 10")),
        "{:?}",
        o.notes
    );
    assert_eq!(read_entry_data(&mut img, o, 1 << 20).unwrap(), c);
    // The lost chain (the reused cluster) is listed.
    assert!(r.entries.iter().any(|e| e.path == "/LOST.DIR/FILE0001.CHK"));
}

#[test]
fn deleted_files_not_overwritten_are_byte_identical() {
    let mut f = FatImage::new(FsKind::Fat32, 140_000, 1);
    let root = f.root();
    let (dir, hd) = f.mkdir(root, "Old Album");
    let p = noise(20, 12_345);
    let q = noise(21, 777);
    let hp = f.file(dir, "Grandma's birthday.JPG", &p);
    let hq = f.file(dir, "NOTE.TXT", &q);
    let s = noise(22, 4096);
    let hs = f.file(root, "lonely.bin", &s);
    f.file(root, "alive.txt", b"alive");
    f.delete(hp);
    f.delete(hq);
    f.delete(hd);
    f.delete(hs);
    let img = f.finish();
    let mut img = open(img, BadRanges::new());
    let r = analyze(&mut img, all_opts());
    let d = find_deleted(&r, "/Old Album");
    assert_eq!(d.kind, EntryKind::Directory);
    assert_eq!(d.recovery, Some(Recovery::Good));
    let e = find_deleted(&r, "/Old Album/Grandma's birthday.JPG");
    assert_eq!(e.recovery, Some(Recovery::Good));
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), p);
    let e = find_deleted(&r, "/Old Album/_OTE.TXT");
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), q);
    let e = find_deleted(&r, "/lonely.bin");
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), s);
    assert!(r.deleted.iter().all(|e| e.deleted));
    // Without the option no deleted entries are listed.
    let r = analyze(&mut img, FsOptions::default());
    assert!(r.deleted.is_empty());
}

#[test]
fn fragmented_files_are_followed() {
    let mut f = FatImage::new(FsKind::Fat16, 40_000, 1);
    let root = f.root();
    let mut handles = Vec::new();
    for i in 0..10 {
        handles.push(f.file(root, &format!("F{i}.BIN"), &noise(30 + i, 1500)));
    }
    for h in handles.iter().step_by(2) {
        f.delete(*h);
    }
    let big = noise(99, 40_000);
    f.file(root, "big fragmented.bin", &big);
    let img = f.finish();
    let mut img = open(img, BadRanges::new());
    let r = analyze(&mut img, FsOptions::default());
    let e = find(&r, "/big fragmented.bin");
    assert!(e.extents.len() > 5, "{:?}", e.extents);
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), big);
    for i in (1..10).step_by(2) {
        let e = find(&r, &format!("/F{i}.BIN"));
        assert_eq!(
            read_entry_data(&mut img, e, 1 << 20).unwrap(),
            noise(30 + i, 1500)
        );
    }
}

#[test]
fn first_fat_unreadable_reads_the_second() {
    let mut f = FatImage::new(FsKind::Fat16, 40_000, 1);
    let root = f.root();
    let mut hs = Vec::new();
    for i in 0..6 {
        hs.push(f.file(root, &format!("F{i}.BIN"), &noise(40 + i, 3000)));
    }
    f.delete(hs[1]);
    let big = noise(50, 9000);
    f.file(root, "BIG.BIN", &big);
    let (reserved, fs) = (f.reserved, f.fat_sectors);
    let img = f.finish();
    // The whole first FAT is unreadable.
    let bad = BadRanges::from_ranges([ByteRange::new(reserved * 512, (reserved + fs) * 512)]);
    let mut img = open(img, bad);
    let r = analyze(&mut img, FsOptions::default());
    let e = find(&r, "/BIG.BIN");
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), big);
    assert!(
        r.issues.iter().any(|i| i.message.contains("other copy")),
        "{:?}",
        r.issues
    );
    assert_eq!(r.summary.intact_files, 6);
}

#[test]
fn fat_copies_that_disagree_are_reported() {
    let mut f = FatImage::new(FsKind::Fat12, 4000, 1);
    let root = f.root();
    f.file(root, "A.TXT", &noise(1, 3000));
    let (reserved, fs) = (f.reserved, f.fat_sectors);
    let mut img = f.finish();
    // Change an entry in the second copy only.
    let second = ((reserved + fs) * 512) as usize;
    img[second + 30] ^= 0x55;
    let mut img = open(img, BadRanges::new());
    let r = analyze(&mut img, FsOptions::default());
    assert!(
        r.issues.iter().any(|i| i.message.contains("disagree")),
        "{:?}",
        r.issues
    );
    assert_eq!(r.summary.intact_files, 1);
}

#[test]
fn zeroed_active_fat_sectors_are_read_from_the_other_copy() {
    // Found on a real USB SSD: the first 64 KiB of FAT 1 overwritten with
    // zeros (readable, so not "unrescued"); every chain then ran into a free
    // cluster and 42 of 45 files came out damaged. FAT 2 still has them.
    let mut f = FatImage::new(FsKind::Fat32, 140_000, 1);
    let root = f.root();
    let sub = f.mkdir(root, "DCIM").0;
    let a = noise(70, 9000);
    let b = noise(71, 20_000);
    f.file(sub, "IMG_0001.JPG", &a);
    f.file(root, "notes.txt", &b);
    let reserved = f.reserved;
    let mut img = f.finish();
    let fat1 = (reserved * 512) as usize;
    img[fat1..fat1 + 4096].fill(0);
    let mut di = open(img, BadRanges::new());
    let r = analyze(&mut di, FsOptions::default());
    assert_eq!(r.summary.intact_files, 2, "{:?}", r.issues);
    assert_eq!(r.summary.damaged_files, 0, "{:?}", r.issues);
    assert!(
        r.issues
            .iter()
            .any(|i| i.message.contains("taken from the other copy")),
        "{:?}",
        r.issues
    );
    for (path, want) in [("/DCIM/IMG_0001.JPG", &a), ("/notes.txt", &b)] {
        let e = find(&r, path);
        let out = read_entry_data(&mut di, e, 1 << 20).unwrap();
        assert!(out == *want, "{path}");
    }
}

#[test]
fn fat32_boot_sector_lost_uses_the_backup() {
    let mut f = FatImage::new(FsKind::Fat32, 140_000, 1);
    let root = f.root();
    let a = noise(60, 5000);
    f.file(root, "photo.jpg", &a);
    let mut img = f.finish();
    // Zeroed boot sector.
    img[..512].fill(0);
    let mut di = open(img.clone(), BadRanges::new());
    assert!(probe(&mut di));
    let r = analyze(&mut di, FsOptions::default());
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("backup boot sector")));
    assert_eq!(
        read_entry_data(&mut di, find(&r, "/photo.jpg"), 1 << 20).unwrap(),
        a
    );
    // Unrescued boot sector.
    let mut di = open(img, BadRanges::from_ranges([ByteRange::new(0, 512)]));
    let r = analyze(&mut di, FsOptions::default());
    assert_eq!(r.kind, FsKind::Fat32);
    assert_eq!(r.summary.intact_files, 1);
}

#[test]
fn damaged_data_and_unreadable_directories() {
    let mut f = FatImage::new(FsKind::Fat32, 140_000, 1);
    let root = f.root();
    let a = noise(70, 8000);
    let ha = f.file(root, "damaged.jpg", &a);
    let (dir, hd) = f.mkdir(root, "Lost Parent");
    let (sub, _) = f.mkdir(dir, "Child Album");
    let k = noise(71, 3000);
    f.file(sub, "kid.jpg", &k);
    f.file(dir, "in parent.txt", b"gone with the parent");
    let first_a = f.cluster_offset(ha.first);
    let dir_off = f.cluster_offset(hd.first);
    let img = f.finish();
    let bad = BadRanges::from_ranges([
        ByteRange::new(first_a + 1024, first_a + 2048),
        ByteRange::new(dir_off, dir_off + 512),
    ]);
    let mut img = open(img, bad);
    let r = analyze(&mut img, FsOptions::default());
    let e = find(&r, "/damaged.jpg");
    match &e.status {
        Status::Damaged { bad_bytes, .. } => assert_eq!(*bad_bytes, 1024),
        s => panic!("{s:?}"),
    }
    let d = find(&r, "/Lost Parent");
    assert!(d.is_unknown());
    assert!(r.entries.iter().any(|e| e.kind == EntryKind::Lost));
    // The child directory is found again by the lost cluster scan.
    let kid = find(&r, "/LOST.DIR/DIR0001/kid.jpg");
    assert!(kid.reconstructed);
    assert_eq!(read_entry_data(&mut img, kid, 1 << 20).unwrap(), k);
    // The file in the lost directory is a lost chain.
    let chk = find(&r, "/LOST.DIR/FILE0001.CHK");
    assert!(read_entry_data(&mut img, chk, 1 << 20)
        .unwrap()
        .starts_with(b"gone with the parent"));
}

#[test]
fn loops_and_cross_links_terminate() {
    let mut f = FatImage::new(FsKind::Fat16, 40_000, 1);
    let root = f.root();
    let h1 = f.file(root, "ONE.BIN", &noise(1, 3000));
    let h2 = f.file(root, "TWO.BIN", &noise(2, 3000));
    let (reserved, fs) = (f.reserved, f.fat_sectors);
    let mut img = f.finish();
    for copy in 0..2 {
        let base = ((reserved + copy * fs) * 512) as usize;
        // ONE's second cluster points back to its first: a loop.
        let c = (h1.first + 1) as usize;
        img[base + c * 2..base + c * 2 + 2].copy_from_slice(&(h1.first as u16).to_le_bytes());
        // TWO's first cluster points into ONE: a cross-link.
        let c = h2.first as usize;
        img[base + c * 2..base + c * 2 + 2].copy_from_slice(&(h1.first as u16 + 1).to_le_bytes());
    }
    let mut img = open(img, BadRanges::new());
    let r = analyze(&mut img, all_opts());
    assert!(
        r.issues.iter().any(|i| i.message.contains("cross-linked")),
        "{:?}",
        r.issues
    );
    let one = find(&r, "/ONE.BIN");
    assert!(matches!(one.status, Status::Damaged { .. }), "{:?}", one);
}

#[test]
fn garbage_and_mutations_do_not_panic() {
    let mut f = FatImage::new(FsKind::Fat16, 8000, 1);
    let root = f.root();
    let mut hs = Vec::new();
    for i in 0..30 {
        let (d, _) = f.mkdir(root, &format!("Dir {i}"));
        hs.push(f.file(
            d,
            &format!("a long file name number {i}.txt"),
            &noise(i, 700),
        ));
    }
    for h in hs.iter().step_by(3) {
        f.delete(*h);
    }
    let base = f.finish();
    let mut x = 0x1234_5678_9ABC_DEF0u64;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for round in 0..300 {
        let mut img = base.clone();
        let n = 1 + rnd() % 200;
        // Hit the metadata area hardest.
        let meta = 200 * 512;
        for _ in 0..n {
            let pos = if round % 3 == 0 {
                rnd() as usize % img.len()
            } else {
                rnd() as usize % meta
            };
            img[pos] = rnd() as u8;
        }
        if round % 7 == 0 {
            img.truncate(rnd() as usize % img.len());
        }
        let mut di = open(img, BadRanges::new());
        if probe(&mut di) {
            let r = analyze(&mut di, all_opts());
            assert!(r.entries.len() + r.deleted.len() < 1_000_000);
        }
    }
    // Pure garbage.
    for seed in 0..50 {
        let mut g = noise(seed, 64 * 1024);
        g[510] = 0x55;
        g[511] = 0xAA;
        let mut di = open(g, BadRanges::new());
        if probe(&mut di) {
            let _ = analyze(&mut di, all_opts());
        }
    }
}

#[test]
fn lfn_checksum_matches_the_specification_example() {
    // Checksum of "FOO     BAR", computed by hand from the fatgen103 rule.
    let mut s = 0u8;
    for &c in b"FOO     BAR" {
        s = (if s & 1 != 0 { 0x80u8 } else { 0 })
            .wrapping_add(s >> 1)
            .wrapping_add(c);
    }
    assert_eq!(lfn_checksum(b"FOO     BAR"), s);
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(b"README  TXT");
    e[12] = 0x18;
    assert_eq!(short_name(&e, None), "readme.txt");
    e[0] = 0x05;
    assert_eq!(short_name(&e, None), "σeadme.txt");
}
