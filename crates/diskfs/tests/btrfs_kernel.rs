// SPDX-License-Identifier: GPL-3.0-or-later
//! btrfs volumes written by the Linux kernel: deleted files recovered from
//! older tree blocks, and a two-device RAID1 volume read from either member
//! or both. The images come from `btrfs-kernel-fixture.sh` (needs sudo to
//! loop-mount); the test runs when `DS_BTRFS_KERNEL_FIXTURE` names its
//! output directory and is skipped otherwise.

mod fs_common;

use std::fs;
use std::path::PathBuf;

use drivesalvage_discfs::{BadRanges, ByteRange, ExtentKind, Recovery};
use drivesalvage_diskfs::btrfs::{self, BtrfsOptions};
use fs_common::*;

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_BTRFS_KERNEL_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_BTRFS_KERNEL_FIXTURE (see tests/btrfs-kernel-fixture.sh)");
            None
        }
    }
}

#[test]
fn deleted_files_come_back_from_old_tree_blocks() {
    let Some(dir) = fixture() else { return };
    let mut im = open(&dir.join("del.img"), BadRanges::new());
    let o = BtrfsOptions {
        deleted: true,
        ..BtrfsOptions::default()
    };
    let rep = btrfs::analyze_devices(&mut im, Vec::new(), o);
    check_tree(&rep, &mut im, &dir.join("src"), &[]);
    let list = fs::read_to_string(dir.join("del.deleted")).unwrap();
    for p in list.lines().filter(|l| !l.is_empty()) {
        let e = rep.deleted.iter().find(|e| e.path == p).unwrap_or_else(|| {
            panic!(
                "{p} not recovered; deleted: {:?}",
                rep.deleted.iter().map(|e| &e.path).collect::<Vec<_>>()
            )
        });
        assert_eq!(e.recovery, Some(Recovery::Good), "{p}");
        let want = fs::read(dir.join("deleted-src").join(&p[1..])).unwrap();
        assert!(data(&mut im, e) == want, "{p} differs");
    }
    // Without the metadata scan the backup roots alone may still hold some.
    let o = BtrfsOptions {
        deleted: true,
        no_metadata_scan: true,
        ..BtrfsOptions::default()
    };
    let rep = btrfs::analyze_devices(&mut im, Vec::new(), o);
    assert!(!rep.details.contains_key("deleted_metadata_scan"));
}

#[test]
fn raid1_members() {
    let Some(dir) = fixture() else { return };
    let src = dir.join("src");
    let a = dir.join("raid1a.img");
    let b = dir.join("raid1b.img");
    for img in [&a, &b] {
        let mut im = open(img, BadRanges::new());
        let rep = btrfs::analyze_devices(&mut im, Vec::new(), BtrfsOptions::default());
        assert!(
            issues(&rep).contains("the volume has 2 devices and 1 was given"),
            "{}",
            issues(&rep)
        );
        check_tree(&rep, &mut im, &src, &[]);
    }
    // The first member unrescued where a file is: the second fills in.
    let want = fs::read(src.join("big/random.bin")).unwrap();
    let hit = find_all(&a, &want[..4096])[0];
    let mut ia = open(
        &a,
        BadRanges::from_ranges([ByteRange::new(hit, hit + 65536)]),
    );
    let mut ib = open(&b, BadRanges::new());
    let rep = btrfs::analyze_devices(&mut ia, vec![&mut ib], BtrfsOptions::default());
    assert!(
        rep.issues
            .iter()
            .all(|i| i.severity == drivesalvage_discfs::Severity::Info),
        "{}",
        issues(&rep)
    );
    let e = entry(&rep, "/big/random.bin");
    assert!(e.extents.iter().any(|x| x.kind == ExtentKind::Synthetic));
    check_tree(&rep, &mut ia, &src, &[]);
}
