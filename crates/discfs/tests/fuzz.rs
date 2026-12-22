// SPDX-License-Identifier: GPL-3.0-or-later
//! Garbage, zeroed and truncated images must never panic, and the totals must
//! stay consistent.
//!
//! Provenance: our own tests; generated images only.

mod common;

use std::io::Cursor;

use common::*;
use drivesalvage_discfs::testkit::{build, noise, Built, Udf};
use drivesalvage_discfs::{analyze, extract, BadRanges, DiscImage, ExtractOptions, SECTOR};

fn bases() -> Vec<Built> {
    vec![
        build(&spec(true, false, false, None)),
        build(&spec(true, true, true, None)),
        build(&spec(false, false, false, Some(Udf::V102))),
        build(&spec(false, false, false, Some(Udf::V250Metadata))),
        build(&spec(false, false, false, Some(Udf::V201Vat))),
        build(&spec(true, true, true, Some(Udf::V250Metadata))),
    ]
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn check(image: Vec<u8>, bad: BadRanges) {
    let mut img = DiscImage::new(Cursor::new(image), 0, bad).unwrap();
    let r = analyze(&mut img);
    let s = &r.summary;
    assert_eq!(s.files, s.intact_files + s.damaged_files + s.unknown_files);
    // The report always serialises.
    serde_json::to_string(&r).unwrap();
}

#[test]
fn mutated_images_do_not_panic() {
    let mut rng = Rng(0x5EED_1234_ABCD_0001);
    for (k, b) in bases().into_iter().enumerate() {
        let n = b.image.len() as u64 / SECTOR;
        for round in 0..150 {
            let mut img = b.image.clone();
            let mut bad = Vec::new();
            match round % 4 {
                // Random sectors replaced with noise.
                0 => {
                    for _ in 0..1 + rng.below(4) {
                        let s = rng.below(n) as usize;
                        let z = noise(rng.next(), 2048);
                        img[s * 2048..(s + 1) * 2048].copy_from_slice(&z);
                    }
                }
                // Random bytes flipped, mostly in metadata.
                1 => {
                    for _ in 0..1 + rng.below(40) {
                        let s = if rng.below(2) == 0 {
                            16 + rng.below(48)
                        } else {
                            rng.below(n)
                        };
                        let i = (s * 2048 + rng.below(2048)) as usize;
                        img[i] ^= 1 << rng.below(8);
                    }
                }
                // Random sectors zeroed (what ddrescue leaves in unread areas).
                2 => {
                    for _ in 0..1 + rng.below(6) {
                        let s = rng.below(n) as usize;
                        img[s * 2048..(s + 1) * 2048].fill(0);
                    }
                }
                // Random bad ranges, byte-granular.
                _ => {
                    for _ in 0..1 + rng.below(6) {
                        let a = rng.below(n * SECTOR);
                        bad.push(drivesalvage_discfs::ByteRange::new(
                            a,
                            a + 1 + rng.below(8192),
                        ));
                    }
                }
            }
            let result = std::panic::catch_unwind(|| check(img, BadRanges::from_ranges(bad)));
            assert!(result.is_ok(), "base {k} round {round} panicked");
        }
    }
}

#[test]
fn degenerate_images_do_not_panic() {
    for len in [0usize, 100, 2048, 16 * 2048, 17 * 2048 + 5, 300 * 2048] {
        check(vec![0; len], BadRanges::new());
        check(vec![0xFF; len], BadRanges::new());
        check(noise(len as u64, len), BadRanges::new());
    }
    // Every byte bad.
    let b = build(&spec(true, true, true, Some(Udf::V102)));
    check(
        b.image.clone(),
        BadRanges::from_ranges([drivesalvage_discfs::ByteRange::new(0, u64::MAX)]),
    );
    // Truncated at many points.
    for b in bases() {
        let n = b.image.len();
        for cut in (0..n).step_by(n / 23 + 1) {
            check(b.image[..cut].to_vec(), BadRanges::new());
        }
    }
}

#[test]
fn extraction_of_garbage_does_not_panic() {
    let mut rng = Rng(77);
    let b = build(&spec(true, true, false, Some(Udf::V102)));
    let n = b.image.len() as u64 / SECTOR;
    for _ in 0..10 {
        let mut image = b.image.clone();
        for _ in 0..20 {
            let i = (rng.below(n) * 2048 + rng.below(2048)) as usize;
            image[i] = rng.next() as u8;
        }
        let mut img = DiscImage::new(Cursor::new(image), 0, BadRanges::new()).unwrap();
        let r = analyze(&mut img);
        let t = TempDir::new("fuzz-extract");
        let opts = ExtractOptions {
            include_damaged: true,
            force: false,
        };
        let _ = extract(&mut img, &r, t.path(), opts).unwrap();
    }
}
