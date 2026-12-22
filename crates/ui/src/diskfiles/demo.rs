// SPDX-License-Identifier: GPL-3.0-or-later
//! A made-up memory card for tests and screenshots: an MBR with one FAT16
//! partition holding photos, a video and documents, two deleted files (one
//! whose space is still free, one written over) and a mapfile that marks a
//! sector of one photo unreadable.
//!
//! Provenance: original code; the volume is built with the FAT test image
//! writer of drivesalvage-diskfs, the photos with the salvage test kit's
//! JPEG encoder.

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage::disk::diskfs::fat::testimg::{noise, FatImage};
use drivesalvage::disk::diskfs::FsKind;
use drivesalvage_salvage::testkit::{jpeg_encode, JpegSpec};

/// Where the partition starts (bytes).
pub const START: u64 = 1 << 20;

fn photo(n: usize) -> Vec<u8> {
    let (w, h) = (320usize, 240usize);
    let rgb: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            let sky = y < h * (40 + n * 7 % 30) / 100;
            if sky {
                [(70 + y / 3) as u8, (130 + y / 4) as u8, 225]
            } else {
                [
                    (30 + (x + n * 37) % 140) as u8,
                    (90 + (y * (n + 1)) % 90) as u8,
                    (40 + (x / 6 + n * 11) % 70) as u8,
                ]
            }
        })
        .collect();
    jpeg_encode(w, h, &rgb, &JpegSpec::color420())
}

/// Write `memory-card.img` and `memory-card.map` into `dir`; returns the
/// image's path.
pub fn card(dir: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let mut f = FatImage::new(FsKind::Fat16, 40_000, 4);
    f.label("CANON_SD");
    let root = f.root();
    let (dcim, _) = f.mkdir(root, "DCIM");
    let (cam, _) = f.mkdir(dcim, "100CANON");
    let mut damaged = None;
    for n in 1..=8 {
        let h = f.file(cam, &format!("IMG_{n:04}.JPG"), &photo(n));
        if n == 3 {
            damaged = Some(h.first);
        }
    }
    f.file(cam, "MVI_0009.MOV", &noise(9, 300_000));
    let gone = f.file(cam, "IMG_0010.JPG", &photo(10));
    let (docs, _) = f.mkdir(root, "Documents");
    f.file(
        docs,
        "Packing list.txt",
        b"Passport\nCharger\nSpare memory card\n",
    );
    f.file(docs, "Tax return 2023.pdf", &noise(11, 60_000));
    // Deleted, then written over by a later file.
    let old = f.file(docs, "Old holiday video.mov", &noise(12, 120_000));
    f.delete(old);
    f.file(docs, "Budget 2024.ods", &noise(13, 150_000));
    // Deleted last: its space is still free.
    f.delete(gone);
    let bad = START + damaged.map_or(0, |c| f.cluster_offset(c)) + 4096;
    let vol = f.finish();
    let sectors = vol.len() as u64 / 512;
    let mut img = vec![0u8; START as usize];
    // MBR: disk signature, one FAT16 (LBA) partition, boot signature.
    img[440..444].copy_from_slice(&0x5EED_CA4Du32.to_le_bytes());
    let e = &mut img[446..462];
    e[4] = 0x0E;
    e[8..12].copy_from_slice(&((START / 512) as u32).to_le_bytes());
    e[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    img[510] = 0x55;
    img[511] = 0xAA;
    img.extend_from_slice(&vol);
    let size = img.len() as u64;
    let path = dir.join("memory-card.img");
    fs::write(&path, img)?;
    // One unreadable sector inside IMG_0003.JPG.
    let map = format!(
        "0x0 +\n0x0 {bad:#x} +\n{bad:#x} 0x200 -\n{:#x} {:#x} +\n",
        bad + 512,
        size - bad - 512
    );
    fs::write(dir.join("memory-card.map"), map)?;
    Ok(path)
}
