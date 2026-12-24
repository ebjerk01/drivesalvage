// SPDX-License-Identifier: GPL-3.0-or-later
//! An HFS+ volume whose volume header at byte 1024 was overwritten with zeros
//! (readable, so not an unrescued area): the alternate header 1024 bytes
//! before the end of the volume finds it. Found on a real USB SSD partition
//! (docs/HWTEST.md): `disk info` saw no file system at all. Generated with
//! the discfs HFS test writer; no external tool.
//!
//! Provenance: our own test.

use std::io::Cursor;

use drivesalvage_discfs::hfs::testkit::{build, HfsFile, HfsSpec};
use drivesalvage_discfs::{read_entry_data, BadRanges, DiscImage};
use drivesalvage_diskfs::{analyze_volume, hfs, partition, probe_volume, FsKind, FsOptions};

fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[test]
fn zeroed_primary_header_uses_the_alternate() {
    let a = noise(1, 5000);
    let b = noise(2, 3 * 2048 + 11);
    let built = build(&HfsSpec::plus(vec![
        HfsFile::new("ReadMe.txt", a.clone()),
        HfsFile::new("Docs/data.bin", b.clone()),
    ]));
    let mut img = built.image.clone();
    let p = built.primary_header as usize;
    img[p..p + 512].fill(0);
    let mut di = DiscImage::new(Cursor::new(img.clone()), 0, BadRanges::new()).unwrap();

    // Byte 1024 alone says nothing; the alternate header does.
    assert_eq!(probe_volume(&mut di), None);
    assert_eq!(hfs::alternate_kind(&mut di), Some(FsKind::HfsPlus));
    let t = partition::read(&mut di);
    assert_eq!(t.scheme, "none", "{t:?}");
    assert_eq!(t.partitions[0].fs, Some(FsKind::HfsPlus));

    let r = analyze_volume(&mut di, FsOptions::default()).expect("a volume");
    assert_eq!(r.kind, FsKind::HfsPlus);
    assert!(
        r.issues.iter().any(|i| i.message.contains("alternate")),
        "{:?}",
        r.issues
    );
    for (path, want) in [("/ReadMe.txt", &a), ("/Docs/data.bin", &b)] {
        let e = r
            .entries
            .iter()
            .find(|e| e.path == path)
            .unwrap_or_else(|| panic!("{path} missing"));
        assert!(
            read_entry_data(&mut di, e, 1 << 20).unwrap() == *want,
            "{path}"
        );
    }

    // An intact volume is not reported through the alternate path.
    let mut ok = DiscImage::new(Cursor::new(built.image), 0, BadRanges::new()).unwrap();
    assert_eq!(probe_volume(&mut ok), Some(FsKind::HfsPlus));
    assert_eq!(hfs::alternate_kind(&mut ok), None);
}

#[test]
fn mbr_disk_ending_in_an_hfs_partition_keeps_its_table() {
    // The last partition's alternate header sits 1024 bytes before the end
    // of the disk: the disk must still be read as MBR, not as one volume.
    let built = build(&HfsSpec::plus(vec![HfsFile::new("a.txt", noise(3, 100))]));
    let start = 2048u64 * 512;
    let mut disk = vec![0u8; start as usize];
    disk.extend_from_slice(&built.image);
    let sectors = (built.image.len() / 512) as u32;
    let e = &mut disk[446..462];
    e[4] = 0xAF;
    e[8..12].copy_from_slice(&2048u32.to_le_bytes());
    e[12..16].copy_from_slice(&sectors.to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;
    let mut di = DiscImage::new(Cursor::new(disk), 0, BadRanges::new()).unwrap();
    let t = partition::read(&mut di);
    assert_eq!(t.scheme, "mbr", "{t:?}");
    assert_eq!(t.partitions[0].fs, Some(FsKind::HfsPlus));
}
