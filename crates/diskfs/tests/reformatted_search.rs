// SPDX-License-Identifier: GPL-3.0-or-later
//! Reformatted volumes and lost-partition search, found on a real USB SSD
//! (docs/HWTEST.md, December 2026):
//!
//! - An XFS (or btrfs) volume made over an old ext4 one keeps the ext4
//!   backup superblock at 128 MiB (mkfs without discard, as on a disk whose
//!   bridge passes no TRIM). The readers were tried in a fixed order and
//!   ext accepted the backup, so the volume was read as the old ext4. A
//!   valid primary structure now wins over a backup copy.
//! - `parts --search` found FAT, exFAT, NTFS and ext only: XFS, btrfs and
//!   HFS+ volumes were not hinted, and their size was unknown.
//!
//! The volumes come from mkfs.ext4, mkfs.xfs and mkfs.btrfs as black boxes
//! (skipped when one is missing) and the discfs HFS+ test writer.
//!
//! Provenance: our own tests.

mod fs_common;

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use drivesalvage_discfs::hfs::testkit::{build, HfsFile, HfsSpec};
use drivesalvage_discfs::BadRanges;
use drivesalvage_diskfs::{analyze_volume, ext, partition, probe_volume, FsKind, FsOptions};
use fs_common::*;

const MIB: u64 = 1 << 20;

/// `mkfs.ext4`, then `mkfs` of `kind` over it without discard, on a new
/// sparse file of `mib` MiB. `None` (skip) when a tool is missing.
fn reformatted(t: &Tmp, name: &str, kind: &str, mib: u64) -> Option<std::path::PathBuf> {
    let (Some(e4), Some(mk)) = (tool("mkfs.ext4"), tool(&format!("mkfs.{kind}"))) else {
        eprintln!("skipped: mkfs.ext4 or mkfs.{kind} is not installed");
        return None;
    };
    let img = t.0.join(name);
    File::create(&img).unwrap().set_len(mib * MIB).unwrap();
    let o = |s: &'static str| OsStr::new(s);
    run(
        &e4,
        &[
            o("-q"),
            o("-F"),
            o("-b"),
            o("4096"),
            o("-E"),
            o("nodiscard"),
            img.as_os_str(),
        ],
    );
    // -K: no discard, so the old blocks stay as on a disk without TRIM.
    run(&mk, &[o("-q"), o("-f"), o("-K"), img.as_os_str()]);
    Some(img)
}

#[test]
fn new_file_system_wins_over_the_old_ext4_backup_superblock() {
    let t = tmp("reformat");
    for (kind, want) in [("xfs", FsKind::Xfs), ("btrfs", FsKind::Btrfs)] {
        let Some(img) = reformatted(&t, &format!("{kind}.img"), kind, 320) else {
            continue;
        };
        let mut di = open(&img, BadRanges::new());
        // The precondition seen on the SSD: ext still finds its backup.
        if !ext::probe(&mut di) {
            eprintln!("skipped: mkfs.{kind} wiped the old ext4 backup superblock here");
            continue;
        }
        assert_eq!(probe_volume(&mut di), Some(want), "{kind}");
        let r = analyze_volume(&mut di, FsOptions::default()).expect("a volume");
        assert_eq!(r.kind, want, "{kind}: {}", issues(&r));
    }
}

/// Copy `src` into `dst` at byte `at`, skipping zero blocks (sparse).
fn place(src: &Path, dst: &mut File, at: u64) -> u64 {
    let mut f = File::open(src).unwrap();
    let mut buf = vec![0u8; 1 << 16];
    let mut pos = 0u64;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            dst.seek(SeekFrom::Start(at + pos)).unwrap();
            dst.write_all(&buf[..n]).unwrap();
        }
        pos += n as u64;
    }
    pos
}

#[test]
fn search_finds_xfs_btrfs_and_hfs_plus_with_their_sizes() {
    let t = tmp("search");
    let Some(x) = reformatted(&t, "x.img", "xfs", 320) else {
        return;
    };
    let Some(b) = tool("mkfs.btrfs") else {
        eprintln!("skipped: mkfs.btrfs is not installed");
        return;
    };
    let bimg = t.0.join("b.img");
    File::create(&bimg).unwrap().set_len(256 * MIB).unwrap();
    run(&b, &[OsStr::new("-q"), OsStr::new("-f"), bimg.as_os_str()]);
    let hfs = build(&HfsSpec::plus(vec![HfsFile::new(
        "a.txt",
        b"hello\n".to_vec(),
    )]));
    let himg = t.0.join("h.img");
    fs::write(&himg, &hfs.image).unwrap();

    // No partition table: three volumes, MiB-aligned, one after the other.
    let disk = t.0.join("disk.img");
    let mut d = File::create(&disk).unwrap();
    let x_at = MIB;
    let x_len = place(&x, &mut d, x_at);
    let b_at = x_at + x_len;
    let b_len = place(&bimg, &mut d, b_at);
    let h_at = b_at + b_len;
    let h_len = place(&himg, &mut d, h_at);
    d.set_len(h_at + h_len + MIB).unwrap();
    drop(d);

    let mut di = open(&disk, BadRanges::new());
    let tab = partition::read_with(&mut di, true, &mut |_, _| true);
    let found: Vec<(u64, u64, Option<FsKind>)> = tab
        .partitions
        .iter()
        .filter(|p| p.found_by_search)
        .map(|p| (p.offset, p.length, p.fs))
        .collect();
    assert_eq!(
        found,
        vec![
            (x_at, x_len, Some(FsKind::Xfs)),
            (b_at, b_len, Some(FsKind::Btrfs)),
            (h_at, h_len, Some(FsKind::HfsPlus)),
        ],
        "{tab:?}"
    );
}
