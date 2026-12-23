// SPDX-License-Identifier: GPL-3.0-or-later
//! HFS+ (plain, HFSX, journaled) and HFS volumes written by the Linux
//! kernel, read through `diskfs::hfs`: every file extracts byte-identically
//! (hard links and symlinks resolved), unrescued data is reported. The
//! images come from `hfs-kernel-fixture.sh` (needs sudo to loop-mount); the
//! test runs when `DS_HFS_KERNEL_FIXTURE` names its output directory.

mod fs_common;

use std::path::PathBuf;

use drivesalvage_discfs::{BadRanges, ByteRange, Status};
use drivesalvage_diskfs::{analyze_volume, probe_volume, FsKind, FsOptions};
use fs_common::*;

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_HFS_KERNEL_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_HFS_KERNEL_FIXTURE (see tests/hfs-kernel-fixture.sh)");
            None
        }
    }
}

#[test]
fn every_variant_reads_back() {
    let Some(dir) = fixture() else { return };
    for (name, src, kind) in [
        ("hfsplus.img", "src", FsKind::HfsPlus),
        ("hfsx.img", "src", FsKind::HfsPlus),
        ("journaled.img", "src", FsKind::HfsPlus),
        ("hfs.img", "src-hfs", FsKind::Hfs),
    ] {
        let mut im = open(&dir.join(name), BadRanges::new());
        assert_eq!(probe_volume(&mut im), Some(kind), "{name}");
        let rep = analyze_volume(&mut im, FsOptions { deleted: true }).unwrap();
        assert_eq!(rep.kind, kind);
        let n = check_tree(&rep, &mut im, &dir.join(src), &[]);
        assert!(n >= 50, "{name}: {n} files");
        if src == "src" {
            let l = entry(&rep, "/many/link");
            assert!(
                l.notes.iter().any(|n| n.contains("../big/numbers.txt")),
                "{:?}",
                l.notes
            );
        }
    }
}

#[test]
fn unrescued_data_is_damaged() {
    let Some(dir) = fixture() else { return };
    let img = dir.join("hfsplus.img");
    let want = std::fs::read(dir.join("src/big/random.bin")).unwrap();
    let hit = find_all(&img, &want[65536..65536 + 4096])[0];
    let mut im = open(
        &img,
        BadRanges::from_ranges([ByteRange::new(hit, hit + 4096)]),
    );
    let rep = analyze_volume(&mut im, FsOptions::default()).unwrap();
    match &entry(&rep, "/big/random.bin").status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => {
            assert_eq!(bad_byte_ranges[0], ByteRange::new(65536, 65536 + 4096))
        }
        s => panic!("{s:?}"),
    }
    assert!(rep.summary.intact_files > 200);
}
