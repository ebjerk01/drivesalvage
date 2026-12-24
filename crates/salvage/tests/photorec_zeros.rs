// SPDX-License-Identifier: GPL-3.0-or-later
//! PhotoRec (black box, skipped when not installed) over an image whose file
//! system was wiped: photos between zero-filled free space. drivesalvage
//! enabled every PhotoRec file type (`fileopt,everything,enable`), and one
//! that is off by default matched the zeros in 80 KiB pieces, so on a real
//! SSD partition (docs/HWTEST.md) 12,810 junk files came back and 21 of 24
//! photos were lost inside them. With PhotoRec's default types every photo
//! comes back byte for byte.
//!
//! Provenance: our own test; the JPEGs come from the crate's test encoder.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use drivesalvage_salvage::photorec::{self, PhotorecOptions};
use drivesalvage_salvage::testkit::{jpeg_encode, JpegSpec};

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
fn photos_between_zeros_are_carved_whole() {
    let Some(program) = photorec::find() else {
        eprintln!("skipped: photorec (testdisk) is not installed");
        return;
    };
    let dir = std::env::temp_dir().join(format!("ds-photorec-zeros-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut spec = JpegSpec::color420();
    spec.app1 = 1;
    let photos: Vec<Vec<u8>> = (0..3u64)
        .map(|k| jpeg_encode(96, 64, &noise(k + 1, 96 * 64 * 3), &spec))
        .collect();
    // Zeros, with the photos at 1 MiB, 2.5 MiB and 4 MiB.
    let mut img = vec![0u8; 6 << 20];
    for (k, p) in photos.iter().enumerate() {
        let at = (1 << 20) + k * (3 << 19);
        img[at..at + p.len()].copy_from_slice(p);
    }
    let image = dir.join("wiped.img");
    fs::write(&image, &img).unwrap();
    let r = photorec::run(
        &PhotorecOptions {
            program,
            image,
            dir: dir.join("pr"),
            timeout: Duration::from_secs(120),
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let mut carved: Vec<Vec<u8>> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![dir.join("pr")];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if d != dir.join("pr") && p.extension().is_some_and(|x| x != "xml") {
                carved.push(fs::read(&p).unwrap());
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
    for (k, p) in photos.iter().enumerate() {
        assert!(
            carved.iter().any(|c| c == p),
            "photo {k} not carved whole; {} file(s) carved: {:?}",
            r.files,
            r.by_extension
        );
    }
    assert!(r.files <= 3, "junk carved from zeros: {:?}", r.by_extension);
}
