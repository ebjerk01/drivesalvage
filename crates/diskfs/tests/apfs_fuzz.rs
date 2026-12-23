// SPDX-License-Identifier: GPL-3.0-or-later
//! Garbage, truncated and mutated APFS containers (with checksums fixed up
//! so the parsers see the damage) must not make the reader panic or hang.

mod apfs_common;
mod fs_common;

use std::io::Cursor;
use std::sync::mpsc;
use std::time::Duration;

use apfs_common::{build, Node, BS};
use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};
use drivesalvage_diskfs::{analyze_volume, apfs, FsOptions};
use fs_common::*;

fn survive(bytes: Vec<u8>, bad: BadRanges, what: &str) {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        let mut img = DiscImage::new(Cursor::new(bytes), 0, bad).unwrap();
        let _ = apfs::probe(&mut img);
        let r = apfs::analyze(&mut img, FsOptions { deleted: true });
        let _ = analyze_volume(&mut img, FsOptions::default());
        let _ = tx.send(r.entries.len());
    });
    match rx.recv_timeout(Duration::from_secs(120)) {
        Ok(_) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what}: analysis did not finish within 120 s")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = h.join();
            panic!("{what}: analysis panicked");
        }
    }
}

fn fletcher64(b: &[u8]) -> u64 {
    const M: u64 = 0xffff_ffff;
    let (mut s1, mut s2) = (0u64, 0u64);
    for w in b[8..].as_chunks::<4>().0 {
        s1 = (s1 + u32::from_le_bytes(*w) as u64) % M;
        s2 = (s2 + s1) % M;
    }
    let c1 = M - (s1 + s2) % M;
    let c2 = M - (s1 + c1) % M;
    (c2 << 32) | c1
}

fn reseal(img: &mut [u8], blk: usize) {
    let b = &mut img[blk * BS..(blk + 1) * BS];
    let c = fletcher64(b);
    b[0..8].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn garbage_with_valid_checksums() {
    let mut r = Rng(9);
    for i in 0..60 {
        let mut b = vec![0u8; 64 * BS];
        for x in b.iter_mut() {
            *x = r.next() as u8;
        }
        b[32..36].copy_from_slice(b"NXSB");
        b[36..40].copy_from_slice(&(BS as u32).to_le_bytes());
        b[40..48].copy_from_slice(&64u64.to_le_bytes());
        b[24..28].copy_from_slice(&0x8000_0001u32.to_le_bytes());
        // Point the object map and descriptor area at random blocks whose
        // checksums are made valid, typed as omap / B-tree nodes.
        b[160..168].copy_from_slice(&(1 + r.below(63)).to_le_bytes());
        for k in 1..64 {
            let o = k * BS;
            let ty: u32 = [0x4000_000b, 0x4000_0002, 0x3, 0xd, 0x8000_0001][(i + k) % 5];
            b[o + 24..o + 28].copy_from_slice(&ty.to_le_bytes());
            if ty == 0xd {
                b[o + 32..o + 36].copy_from_slice(b"APSB");
            }
            reseal(&mut b, k);
        }
        reseal(&mut b, 0);
        survive(b, BadRanges::new(), "garbage");
    }
}

#[test]
fn mutated_synthetic_container() {
    let mut r = Rng(3);
    let mut many = Vec::new();
    for i in 0..300 {
        let n = r.below(3000) as usize;
        many.push((format!("f{i}"), Node::File(r.bytes(n))));
    }
    let tree = vec![
        ("d".to_string(), Node::Dir(many)),
        ("l".to_string(), Node::Link("d/f1".into())),
    ];
    let orig = build(&tree, "Fuzz", true);
    // Metadata: blocks before the first file data (a two-level tree).
    let meta = 9 + 12;
    for round in 0..60 {
        let mut b = orig.clone();
        for _ in 0..(1 + round % 5) {
            let blk = r.below(meta) as usize;
            let off = 32 + r.below(BS as u64 - 32) as usize;
            b[blk * BS + off] ^= 1 << r.below(8);
            if round % 3 != 0 {
                reseal(&mut b, blk);
            }
        }
        survive(b, BadRanges::new(), "mutated");
    }
    for cut in [BS, 3 * BS, 10 * BS, orig.len() / 2] {
        survive(orig[..cut].to_vec(), BadRanges::new(), "truncated");
    }
    for k in 0..12u64 {
        survive(
            orig.clone(),
            BadRanges::from_ranges([ByteRange::new(k * BS as u64, (k + 1) * BS as u64)]),
            "hole",
        );
    }
}
