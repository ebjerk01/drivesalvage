// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of the exFAT reader over volumes made by the test writer.

use std::io::Cursor;

use drivesalvage_discfs::{
    read_entry_data, BadRanges, ByteRange, DiscImage, EntryKind, Recovery, Status,
};

use super::testimg::ExImage;
use super::*;
use crate::fat::testimg::noise;

fn open(data: Vec<u8>, bad: BadRanges) -> DiscImage<Cursor<Vec<u8>>> {
    DiscImage::new(Cursor::new(data), 0, bad).unwrap()
}

fn find<'a>(r: &'a FsReport, path: &str) -> &'a Entry {
    r.entries
        .iter()
        .chain(&r.deleted)
        .find(|e| e.path == path)
        .unwrap_or_else(|| {
            panic!(
                "{path} not listed: {:#?}",
                r.entries
                    .iter()
                    .chain(&r.deleted)
                    .map(|e| &e.path)
                    .collect::<Vec<_>>()
            )
        })
}

const ALL: FsOptions = FsOptions { deleted: true };

#[test]
fn lists_and_reads_files() {
    let mut x = ExImage::new(32768, 3);
    x.label("Kamera");
    let root = x.root;
    let a = noise(1, 10_000);
    let b = noise(2, 50_000);
    let c = noise(3, 5000);
    x.file(root, "IMG_0001.JPG", &a, true);
    x.file(
        root,
        "a rather long file name with æøå and more than thirty characters.mp4",
        &b,
        false,
    );
    let (d, _) = x.mkdir(root, "DCIM");
    let (d2, _) = x.mkdir(d, "100CANON");
    x.file(d2, "IMG_0002.JPG", &c, true);
    x.file(d2, "empty", &[], true);
    // Bytes after the valid data length read as zeros.
    let mut v = noise(4, 9000);
    v[6000..].fill(0);
    x.file_valid(root, "preallocated.bin", &v, 6000, true);
    let img = x.finish();
    let mut img = open(img, BadRanges::new());
    assert!(probe(&mut img));
    let r = analyze(&mut img, FsOptions::default());
    assert_eq!(r.label.as_deref(), Some("Kamera"));
    assert_eq!(r.id.as_deref(), Some("CAFE-F00D"));
    assert!(
        r.issues.iter().all(|i| i.severity < Severity::Warning),
        "{:?}",
        r.issues
    );
    for (p, want) in [
        ("/IMG_0001.JPG", &a[..]),
        (
            "/a rather long file name with æøå and more than thirty characters.mp4",
            &b[..],
        ),
        ("/DCIM/100CANON/IMG_0002.JPG", &c[..]),
        ("/DCIM/100CANON/empty", &[][..]),
        ("/preallocated.bin", &v[..]),
    ] {
        let e = find(&r, p);
        assert_eq!(e.status, Status::Intact, "{p}");
        assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), want, "{p}");
    }
    assert_eq!(
        find(&r, "/IMG_0001.JPG").mtime.as_deref(),
        Some("2024-05-17T10:20:30+01:00")
    );
    assert_eq!(find(&r, "/DCIM").kind, EntryKind::Directory);
    assert_eq!(r.summary.files, 5);
    assert!(!r.entries.iter().any(|e| e.path.starts_with("/LOST.DIR")));
}

#[test]
fn deleted_files() {
    let mut x = ExImage::new(32768, 3);
    let root = x.root;
    let (d, hd) = x.mkdir(root, "Urlaub");
    let a = noise(10, 20_000);
    let b = noise(11, 30_000);
    let c = noise(12, 30_000);
    let k = noise(13, 3000);
    let ha = x.file(d, "strand.jpg", &a, true);
    // Fragment b and c: interleave with small files.
    let s1 = x.file(root, "s1", &noise(14, 100), true);
    let hb = x.file(root, "chain kept.mov", &b, false);
    let hk = x.file(d, "kid.jpg", &k, true);
    let hc = x.file(root, "chain cleared.mov", &c, false);
    x.delete(&s1, false);
    x.delete(&ha, false);
    // Overwrite: a new file reuses the first free cluster (a's first).
    let over = noise(15, 4096);
    x.file(root, "new.txt", &over, true);
    x.delete(&hk, false);
    x.delete(&hd, false);
    x.delete(&hb, false);
    x.delete(&hc, true);
    let img = x.finish();
    let mut img = open(img, BadRanges::new());
    let r = analyze(&mut img, ALL);
    let e = find(&r, "/Urlaub");
    assert!(e.deleted && e.kind == EntryKind::Directory);
    let e = find(&r, "/Urlaub/kid.jpg");
    assert_eq!(e.recovery, Some(Recovery::Good));
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), k);
    let e = find(&r, "/Urlaub/strand.jpg");
    assert_eq!(e.recovery, Some(Recovery::Poor), "{:?}", e.notes);
    let e = find(&r, "/chain kept.mov");
    assert_eq!(e.recovery, Some(Recovery::Good), "{:?}", e.notes);
    assert_eq!(read_entry_data(&mut img, e, 1 << 20).unwrap(), b);
    let e = find(&r, "/chain cleared.mov");
    assert_eq!(e.recovery, Some(Recovery::Partial), "{:?}", e.notes);
    assert!(r.deleted.iter().all(|e| e.deleted));
    let r = analyze(&mut img, FsOptions::default());
    assert!(r.deleted.is_empty());
}

#[test]
fn backup_boot_region_and_unreadable_directories() {
    let mut x = ExImage::new(32768, 3);
    let root = x.root;
    let (d, hd) = x.mkdir(root, "Parent");
    let (d2, _) = x.mkdir(d, "Child");
    let k = noise(20, 7000);
    x.file(d2, "kid.jpg", &k, true);
    x.file(d, "loose.bin", &noise(21, 5000), true);
    let dir_off = x.offset(hd.clusters[0]);
    let mut img = x.finish();
    img[..512].fill(0);
    let bad = BadRanges::from_ranges([ByteRange::new(dir_off, dir_off + 512)]);
    let mut img = open(img, bad);
    let r = analyze(&mut img, FsOptions::default());
    assert!(
        r.issues
            .iter()
            .any(|i| i.message.contains("backup boot region")),
        "{:?}",
        r.issues
    );
    assert!(find(&r, "/Parent").is_unknown());
    let kid = find(&r, "/LOST.DIR/DIR0001/kid.jpg");
    assert!(kid.reconstructed);
    assert_eq!(read_entry_data(&mut img, kid, 1 << 20).unwrap(), k);
    assert!(r.entries.iter().any(|e| e.path == "/LOST.DIR/FILE0001.CHK"));
}

#[test]
fn mutations_do_not_panic() {
    let mut x = ExImage::new(8192, 2);
    let root = x.root;
    let mut hs = Vec::new();
    for i in 0..10 {
        let (d, _) = x.mkdir(root, &format!("directory {i}"));
        hs.push(x.file(
            d,
            &format!("file number {i} with a long name.txt"),
            &noise(i, 1300),
            i % 2 == 0,
        ));
    }
    for h in hs.iter().step_by(3) {
        x.delete(h, h.slot % 2 == 0);
    }
    let base = x.finish();
    let mut s = 0xDEAD_BEEF_u64;
    let mut rnd = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for round in 0..300 {
        let mut img = base.clone();
        for _ in 0..1 + rnd() % 100 {
            let pos = if round % 2 == 0 {
                rnd() as usize % img.len()
            } else {
                rnd() as usize % (300 * 512)
            };
            img[pos] = rnd() as u8;
        }
        if round % 5 == 0 {
            // Keep the boot region valid so the deeper structures are hit.
            img[..24 * 512].copy_from_slice(&base[..24 * 512]);
        }
        if round % 9 == 0 {
            img.truncate(rnd() as usize % img.len());
        }
        let mut di = open(img, BadRanges::new());
        if probe(&mut di) {
            let _ = analyze(&mut di, ALL);
        }
    }
}

#[test]
fn checksums_follow_the_specification() {
    // A set of one File, one Stream and one Name entry: changing any byte
    // but the checksum itself changes the checksum.
    let mut set = vec![[0u8; 32]; 3];
    set[0][0] = 0x85;
    set[1][0] = 0xC0;
    set[2][0] = 0xC1;
    let a = set_checksum(&set);
    set[0][2] = 0x12;
    assert_eq!(set_checksum(&set), a);
    set[2][5] = 1;
    assert_ne!(set_checksum(&set), a);
    // A deleted set (InUse cleared) checks the same.
    let b = set_checksum(&set);
    for e in &mut set {
        e[0] &= 0x7F;
    }
    assert_eq!(set_checksum(&set), b);
    assert_eq!(ex_time(0, 0, 0), None);
}
