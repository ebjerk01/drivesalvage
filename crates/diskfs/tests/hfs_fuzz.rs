// SPDX-License-Identifier: GPL-3.0-or-later
//! Garbage, truncated and mutated HFS+ volumes must not make the disk
//! dispatch (`diskfs::hfs` over the discfs reader) panic or hang.

mod fs_common;

use std::ffi::OsStr;
use std::io::Cursor;
use std::sync::mpsc;
use std::time::Duration;

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};
use drivesalvage_diskfs::{analyze_volume, hfs, probe_volume, FsOptions};
use fs_common::*;

fn survive(bytes: Vec<u8>, bad: BadRanges, what: &str) {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        let mut img = DiscImage::new(Cursor::new(bytes), 0, bad).unwrap();
        let _ = probe_volume(&mut img);
        let r = hfs::analyze(&mut img, FsOptions { deleted: true });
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

#[test]
fn garbage_with_signatures() {
    let mut r = Rng(11);
    for i in 0..60 {
        let mut b = vec![0u8; 1 << 20];
        for x in b.iter_mut().step_by(2) {
            *x = r.next() as u8;
        }
        match i % 3 {
            0 => {
                b[1024..1026].copy_from_slice(b"H+");
                b[1026..1028].copy_from_slice(&4u16.to_be_bytes());
                b[1064..1068].copy_from_slice(&4096u32.to_be_bytes());
            }
            1 => {
                b[1024..1026].copy_from_slice(b"BD");
                b[1044..1048].copy_from_slice(&4096u32.to_be_bytes());
            }
            _ => {
                b[0..2].copy_from_slice(b"ER");
                b[512..514].copy_from_slice(b"PM");
            }
        }
        survive(b, BadRanges::new(), "garbage");
    }
}

#[test]
fn mutated_empty_volume() {
    let mk = tool("mkfs.hfsplus").or_else(|| {
        let p = std::path::PathBuf::from("/usr/sbin/mkfs.hfsplus");
        p.exists().then_some(p)
    });
    let Some(mk) = mk else {
        eprintln!("skipped: mkfs.hfsplus (hfsprogs) is not installed");
        return;
    };
    let t = tmp("hfuzz");
    let img = t.0.join("v.img");
    std::fs::File::create(&img)
        .unwrap()
        .set_len(32 << 20)
        .unwrap();
    run(
        &mk,
        &[OsStr::new("-v"), OsStr::new("fuzz"), img.as_os_str()],
    );
    let orig = std::fs::read(&img).unwrap();
    let used: Vec<usize> = (0..orig.len() / 512)
        .filter(|k| orig[k * 512..(k + 1) * 512].iter().any(|&x| x != 0))
        .collect();
    let mut r = Rng(5);
    for round in 0..40 {
        let mut b = orig.clone();
        for _ in 0..(1 + round % 6) {
            let s = used[r.below(used.len() as u64) as usize];
            b[s * 512 + r.below(512) as usize] ^= 1 << r.below(8);
        }
        survive(b, BadRanges::new(), "mutated");
    }
    for cut in [1024usize, 4096, 1 << 20] {
        survive(orig[..cut].to_vec(), BadRanges::new(), "truncated");
    }
    survive(
        orig.clone(),
        BadRanges::from_ranges([ByteRange::new(1024, 1536)]),
        "no primary header",
    );
}
