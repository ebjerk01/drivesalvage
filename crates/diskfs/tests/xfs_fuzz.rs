// SPDX-License-Identifier: GPL-3.0-or-later
//! Garbage, truncated and mutated XFS volumes must not make the reader
//! panic, hang or allocate without bound.

mod fs_common;

use std::ffi::OsStr;
use std::io::Cursor;
use std::sync::mpsc;
use std::time::Duration;

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};
use drivesalvage_diskfs::{analyze_volume, xfs, FsOptions};
use fs_common::*;

fn survive(bytes: Vec<u8>, bad: BadRanges, what: &str) {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        let mut img = DiscImage::new(Cursor::new(bytes), 0, bad).unwrap();
        let p = xfs::probe(&mut img);
        let r = xfs::analyze(&mut img, FsOptions { deleted: true });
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

#[test]
fn garbage_with_a_magic_number() {
    let mut r = Rng(3);
    for i in 0..80 {
        let mut b = vec![0u8; 1 << 20];
        for x in b.iter_mut().step_by(3) {
            *x = r.next() as u8;
        }
        b[0..4].copy_from_slice(b"XFSB");
        if i % 2 == 0 {
            // Plausible v4 geometry so the deeper code runs.
            b[4..8].copy_from_slice(&4096u32.to_be_bytes());
            b[8..16].copy_from_slice(&256u64.to_be_bytes());
            b[56..64].copy_from_slice(&(r.below(4096)).to_be_bytes());
            b[84..88].copy_from_slice(&64u32.to_be_bytes());
            b[88..92].copy_from_slice(&4u32.to_be_bytes());
            b[100..102].copy_from_slice(&0x0004u16.to_be_bytes());
            b[102..104].copy_from_slice(&512u16.to_be_bytes());
            b[104..106].copy_from_slice(&256u16.to_be_bytes());
            b[106..108].copy_from_slice(&16u16.to_be_bytes());
            b[120] = 12;
            b[122] = 8;
            b[123] = 4;
            b[124] = 6;
            b[192] = 0;
        }
        survive(b, BadRanges::new(), "garbage");
    }
}

#[test]
fn mutated_real_volume() {
    let Some(mk) = tool("mkfs.xfs") else {
        eprintln!("skipped: mkfs.xfs is not installed");
        return;
    };
    let t = tmp("xfuzz");
    let src = t.0.join("src");
    populate(&src, 300);
    let img = t.0.join("v.img");
    std::fs::File::create(&img)
        .unwrap()
        .set_len(320 << 20)
        .unwrap();
    run(
        &mk,
        &[
            OsStr::new("-q"),
            OsStr::new("-f"),
            OsStr::new("-p"),
            src.as_os_str(),
            img.as_os_str(),
        ],
    );
    let orig = std::fs::read(&img).unwrap();
    // Metadata blocks: v5 headers carry the file system UUID.
    let uuid = orig[32..48].to_vec();
    let meta: Vec<usize> = (0..orig.len() / 512)
        .map(|k| k * 512)
        .filter(|p| orig[*p..*p + 512].windows(16).any(|w| w == &uuid[..]))
        .collect();
    assert!(!meta.is_empty());
    let mut r = Rng(77);
    for round in 0..30 {
        let mut b = orig.clone();
        for _ in 0..(1 + round % 8) {
            let blk = meta[r.below(meta.len() as u64) as usize];
            let off = blk + r.below(512) as usize;
            b[off] ^= 1 << r.below(8);
        }
        survive(b, BadRanges::new(), "mutated");
    }
    // Hostile log records: a valid header (this volume's UUID) over random
    // operations sprinkled with inode and buffer item signatures.
    let heads = find_all(&img, &[0xfe, 0xed, 0xba, 0xbe]);
    let head = heads
        .iter()
        .copied()
        .find(|p| p % 512 == 0)
        .expect("a log record") as usize;
    for round in 0..20u32 {
        let mut b = orig.clone();
        let len = 512 * (1 + r.below(63) as usize);
        b[head + 12..head + 16].copy_from_slice(&(len as u32).to_be_bytes());
        b[head + 40..head + 44].copy_from_slice(&(r.below(2000) as u32).to_be_bytes());
        b[head + 320..head + 324]
            .copy_from_slice(&(if round % 3 == 0 { 1u32 << 18 } else { 32768 }).to_be_bytes());
        let d = head + 512;
        let mut p = d;
        while p + 80 < d + len {
            let n = r.below(120) as usize;
            b[p..p + 4].copy_from_slice(&(r.next() as u32).to_be_bytes());
            b[p + 4..p + 8].copy_from_slice(&(n as u32).to_be_bytes());
            let body = p + 12;
            for x in b[body..body + n.min(60)].iter_mut() {
                *x = r.next() as u8;
            }
            match r.below(3) {
                0 => b[body..body + 2].copy_from_slice(&0x123bu16.to_le_bytes()),
                1 => b[body..body + 2].copy_from_slice(&0x123cu16.to_le_bytes()),
                _ => {}
            }
            b[body + 2..body + 4].copy_from_slice(&(r.below(6) as u16).to_le_bytes());
            p = body + n;
        }
        survive(b, BadRanges::new(), "hostile log");
    }
    for cut in [4096usize, 1 << 20, 30 << 20, orig.len() / 2] {
        survive(orig[..cut].to_vec(), BadRanges::new(), "truncated");
    }
    let mut r = Rng(5);
    for _ in 0..10 {
        let s = r.below(orig.len() as u64 / 4);
        survive(
            orig.clone(),
            BadRanges::from_ranges([ByteRange::new(s, s + 65536)]),
            "holes",
        );
    }
}
