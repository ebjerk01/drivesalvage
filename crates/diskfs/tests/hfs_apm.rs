// SPDX-License-Identifier: GPL-3.0-or-later
//! An HFS+ volume behind an Apple partition map with 2048-byte map blocks,
//! the layout of the disk images macOS makes (`hdiutil`, DMG files) and of
//! Mac CDs: the map entries are at 2048, 4096, ... instead of 512, 1024.
//! The map is written here from Inside Macintosh: Devices (Driver Descriptor
//! Record, partition map entries); the volume is `mkfs.hfsplus`'s.

mod fs_common;

use std::ffi::OsStr;
use std::io::Cursor;

use drivesalvage_discfs::{BadRanges, DiscImage};
use drivesalvage_diskfs::{analyze_volume, probe_volume, FsKind, FsOptions};
use fs_common::*;

fn entry(b: &mut [u8], at: usize, map_blocks: u32, start: u32, count: u32, name: &str, ty: &str) {
    let e = &mut b[at..at + 512];
    e[0..2].copy_from_slice(b"PM");
    e[4..8].copy_from_slice(&map_blocks.to_be_bytes());
    e[8..12].copy_from_slice(&start.to_be_bytes());
    e[12..16].copy_from_slice(&count.to_be_bytes());
    e[16..16 + name.len()].copy_from_slice(name.as_bytes());
    e[48..48 + ty.len()].copy_from_slice(ty.as_bytes());
}

#[test]
fn apm_with_2048_byte_blocks() {
    let mk = tool("mkfs.hfsplus").or_else(|| {
        let p = std::path::PathBuf::from("/usr/sbin/mkfs.hfsplus");
        p.exists().then_some(p)
    });
    let Some(mk) = mk else {
        eprintln!("skipped: mkfs.hfsplus (hfsprogs) is not installed");
        return;
    };
    let t = tmp("hapm");
    let img = t.0.join("v.img");
    std::fs::File::create(&img)
        .unwrap()
        .set_len(16 << 20)
        .unwrap();
    run(
        &mk,
        &[OsStr::new("-v"), OsStr::new("Fonts"), img.as_os_str()],
    );
    let vol = std::fs::read(&img).unwrap();
    const UNIT: usize = 2048;
    let start = 16; // the volume at 32 KiB, as in macOS images
    let mut disk = vec![0u8; start * UNIT + vol.len() + UNIT];
    let blocks = (disk.len() / UNIT) as u32;
    disk[0..2].copy_from_slice(b"ER");
    disk[2..4].copy_from_slice(&(UNIT as u16).to_be_bytes());
    disk[4..8].copy_from_slice(&blocks.to_be_bytes());
    entry(&mut disk, UNIT, 2, 1, 2, "Apple", "Apple_partition_map");
    let n = (vol.len() / UNIT) as u32;
    entry(
        &mut disk,
        2 * UNIT,
        2,
        start as u32,
        n,
        "disk image",
        "Apple_HFS",
    );
    disk[start * UNIT..start * UNIT + vol.len()].copy_from_slice(&vol);
    // Nothing at 512: only the 2048-byte block holds the map.
    assert_eq!(&disk[512..514], b"\0\0");

    let mut di = DiscImage::new(Cursor::new(disk), 0, BadRanges::new()).unwrap();
    assert_eq!(probe_volume(&mut di), Some(FsKind::HfsPlus));
    let r = analyze_volume(&mut di, FsOptions::default()).expect("a volume");
    assert_eq!(r.kind, FsKind::HfsPlus);
    assert_eq!(r.label.as_deref(), Some("Fonts"));
    assert_eq!(
        r.details.get("volume_offset").map(String::as_str),
        Some("32768")
    );
}
