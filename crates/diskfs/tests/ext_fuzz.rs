// SPDX-License-Identifier: GPL-3.0-or-later
//! Garbage, truncated and mutated ext volumes must not make the reader
//! panic, hang or allocate without bound.

mod ext_common;

use std::io::Cursor;
use std::sync::mpsc;
use std::time::Duration;

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};
use drivesalvage_diskfs::{analyze_volume, ext, FsOptions};
use ext_common::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Analyse `bytes` on another thread; fail if it panics or takes too long.
fn survive(bytes: Vec<u8>, bad: BadRanges, what: &str) {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        let mut img = DiscImage::new(Cursor::new(bytes), 0, bad).unwrap();
        let p = ext::probe(&mut img);
        let _ = ext::kind(&mut img);
        let r = ext::analyze(&mut img, FsOptions { deleted: true });
        let _ = analyze_volume(&mut img, FsOptions { deleted: false });
        let _ = tx.send((p, r.entries.len() + r.deleted.len()));
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(_) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what}: analysis did not finish within 60 s")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = h.join();
            panic!("{what}: analysis panicked");
        }
    }
}

#[test]
fn garbage_with_a_magic_number() {
    let mut r = Rng(7);
    for i in 0..200 {
        let mut b = vec![0u8; 256 * 1024];
        for x in b.iter_mut().step_by(3) {
            *x = r.next() as u8;
        }
        // A superblock-looking header with random geometry.
        b[1024 + 0x38] = 0x53;
        b[1024 + 0x39] = 0xEF;
        if i % 2 == 0 {
            // Plausible small geometry so the deeper code runs.
            let put = |b: &mut Vec<u8>, o: usize, v: u32| {
                b[1024 + o..1024 + o + 4].copy_from_slice(&v.to_le_bytes())
            };
            put(&mut b, 0x0, 32); // inodes
            put(&mut b, 0x4, 256); // blocks
            put(&mut b, 0x14, 1); // first data block
            put(&mut b, 0x18, 0); // 1 KiB blocks
            put(&mut b, 0x20, 8192);
            put(&mut b, 0x28, 32);
            put(&mut b, 0x4C, 1);
            b[1024 + 0x58] = 128;
            b[1024 + 0x59] = 0;
            put(&mut b, 0x60, (r.next() as u32) & 0x86D2);
        }
        survive(b, BadRanges::new(), &format!("garbage {i}"));
    }
}

#[test]
fn mutated_real_volumes() {
    if tool("mke2fs").is_none() {
        eprintln!("skipped: mke2fs is not installed");
        return;
    }
    let t = tmp("fuzz");
    let src = t.0.join("src");
    populate(
        &src,
        Content {
            trailing_hole: false,
            far_data: false,
            many: 30,
            islands: 60,
        },
    );
    let mut r = Rng(0xD5_5A17);
    for (n, args) in [
        (
            "e4",
            &[
                "-t",
                "ext4",
                "-b",
                "1024",
                "-O",
                "metadata_csum,inline_data",
            ][..],
        ),
        ("e3", &["-t", "ext3", "-b", "1024"][..]),
        ("e2", &["-t", "ext2", "-b", "1024"][..]),
    ] {
        let img = t.0.join(format!("{n}.img"));
        mkfs(&src, &img, args, "12M");
        let base = std::fs::read(&img).unwrap();
        // Metadata lives mostly in the first groups: mutate there.
        let hot = base.len().min(1 << 20);
        for i in 0..120 {
            let mut b = base.clone();
            let flips = 1 + r.next() % 64;
            for _ in 0..flips {
                let at = (r.next() as usize) % hot;
                b[at] = r.next() as u8;
            }
            if i % 10 == 0 {
                b.truncate((r.next() as usize) % base.len());
            }
            let bad = if i % 3 == 0 {
                let s = r.next() % hot as u64;
                BadRanges::from_ranges([ByteRange::new(s, s + 1 + r.next() % 65536)])
            } else {
                BadRanges::new()
            };
            survive(b, bad, &format!("{n} mutation {i}"));
        }
    }
}
