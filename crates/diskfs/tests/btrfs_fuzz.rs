// SPDX-License-Identifier: GPL-3.0-or-later
//! Garbage, truncated and mutated btrfs volumes must not make the reader
//! panic, hang or allocate without bound.

mod fs_common;

use std::ffi::OsStr;
use std::io::Cursor;
use std::sync::mpsc;
use std::time::Duration;

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};
use drivesalvage_diskfs::btrfs::{self, BtrfsOptions};
use drivesalvage_diskfs::{analyze_volume, FsOptions};
use fs_common::*;

/// Analyse `bytes` on another thread; fail if it panics or takes too long.
fn survive(bytes: Vec<u8>, bad: BadRanges, what: &str) {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        let mut img = DiscImage::new(Cursor::new(bytes), 0, bad).unwrap();
        let p = btrfs::probe(&mut img);
        let r = btrfs::analyze_devices(
            &mut img,
            Vec::new(),
            BtrfsOptions {
                deleted: true,
                verify_data: true,
                no_metadata_scan: false,
            },
        );
        let _ = analyze_volume(&mut img, FsOptions { deleted: false });
        let _ = tx.send((p, r.entries.len() + r.deleted.len()));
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

/// CRC-32C (Castagnoli, reflected, init and final inversion).
fn crc32c(d: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in d {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
        }
    }
    !c
}

#[test]
fn garbage_with_a_magic_number() {
    let mut r = Rng(11);
    for i in 0..60 {
        let mut b = vec![0u8; 512 * 1024];
        for x in b.iter_mut().step_by(5) {
            *x = r.next() as u8;
        }
        b[0x10040..0x10048].copy_from_slice(b"_BHRfS_M");
        b[0x10030..0x10038].copy_from_slice(&0x10000u64.to_le_bytes());
        if i % 2 == 0 {
            // Plausible geometry so the deeper code runs.
            b[0x10090..0x10094].copy_from_slice(&4096u32.to_le_bytes());
            b[0x10094..0x10098].copy_from_slice(&16384u32.to_le_bytes());
            b[0x100c4] = 0;
            b[0x100c5] = 0;
            let c = crc32c(&b[0x10020..0x11000]);
            b[0x10000..0x10004].copy_from_slice(&c.to_le_bytes());
        }
        survive(b, BadRanges::new(), "garbage");
    }
}

#[test]
fn mutated_real_volume() {
    let Some(mk) = tool("mkfs.btrfs") else {
        eprintln!("skipped: mkfs.btrfs is not installed");
        return;
    };
    let t = tmp("fuzz");
    let src = t.0.join("src");
    populate(&src, 40);
    let img = t.0.join("v.img");
    std::fs::File::create(&img)
        .unwrap()
        .set_len(160 << 20)
        .unwrap();
    run(
        &mk,
        &[
            OsStr::new("-q"),
            OsStr::new("-f"),
            OsStr::new("--compress"),
            OsStr::new("zstd"),
            OsStr::new("--rootdir"),
            src.as_os_str(),
            img.as_os_str(),
        ],
    );
    let orig = std::fs::read(&img).unwrap();
    // Where the metadata is: every 4 KiB block that carries the fsid at 0x20.
    let fsid = orig[0x10020..0x10030].to_vec();
    let meta: Vec<usize> = (0..orig.len() / 4096)
        .map(|k| k * 4096)
        .filter(|p| orig[p + 0x20..p + 0x30] == fsid[..])
        .collect();
    assert!(!meta.is_empty());
    let mut r = Rng(99);
    for round in 0..25 {
        let mut b = orig.clone();
        for _ in 0..(1 + round % 8) {
            let blk = meta[r.below(meta.len() as u64) as usize];
            let off = blk + r.below(16384) as usize;
            if off < b.len() {
                b[off] ^= 1 << r.below(8);
            }
        }
        if round % 5 == 0 {
            // Also a superblock hit.
            b[0x10000 + r.below(4096) as usize] ^= 0xFF;
        }
        survive(b, BadRanges::new(), "mutated");
    }
    // Truncated at many places, and with unrescued holes.
    for cut in [70_000usize, 1 << 20, 8 << 20, 30 << 20, orig.len() - 4096] {
        survive(
            orig[..cut.min(orig.len())].to_vec(),
            BadRanges::new(),
            "truncated",
        );
    }
    let mut r = Rng(5);
    for _ in 0..10 {
        let s = r.below(orig.len() as u64 - 65536);
        survive(
            orig.clone(),
            BadRanges::from_ranges([ByteRange::new(s, s + 65536)]),
            "holes",
        );
    }
}
