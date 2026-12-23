// SPDX-License-Identifier: GPL-3.0-or-later
//! An XFS volume written by the Linux kernel, with files deleted: every
//! remaining file reads back identically; the deleted names are found in
//! the directories' free space and in the journal, and where the journal
//! still holds a block map that no live file reuses, the data is back. The image comes
//! from `xfs-kernel-fixture.sh` (needs sudo to loop-mount); the test runs
//! when `DS_XFS_KERNEL_FIXTURE` names its output directory.

mod fs_common;

use std::fs;
use std::path::PathBuf;

use drivesalvage_discfs::{BadRanges, Recovery};
use drivesalvage_diskfs::{xfs, FsOptions};
use fs_common::*;

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_XFS_KERNEL_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_XFS_KERNEL_FIXTURE (see tests/xfs-kernel-fixture.sh)");
            None
        }
    }
}

#[test]
fn deleted_names_are_listed() {
    let Some(dir) = fixture() else { return };
    let mut im = open(&dir.join("del.img"), BadRanges::new());
    let rep = xfs::analyze(&mut im, FsOptions { deleted: true });
    check_tree(&rep, &mut im, &dir.join("src"), &[]);
    let list = fs::read_to_string(dir.join("del.deleted")).unwrap();
    let (mut found, mut good) = (0, 0);
    for p in list.lines().filter(|l| !l.is_empty()) {
        if let Some(e) = rep.deleted.iter().find(|e| e.path == p) {
            found += 1;
            assert!(e.deleted);
            assert!(e.recovery.is_some());
            if e.recovery == Some(Recovery::Partial) {
                let want = fs::read(dir.join("deleted-src").join(&p[1..])).unwrap();
                assert!(data(&mut im, e) == want, "{p} differs");
                good += 1;
            }
        }
    }
    // Folders removed with rm -r come back with their names.
    for d in ["/tree", "/tree/a", "/tree/a/b"] {
        assert!(
            rep.deleted
                .iter()
                .any(|e| e.path == d && e.kind == drivesalvage_discfs::EntryKind::Directory),
            "{d} not listed"
        );
    }
    // Names can be overwritten by later entries; most survive.
    assert!(
        found * 2 >= list.lines().count(),
        "only {found} deleted names found: {:?}",
        rep.deleted.iter().map(|e| &e.path).collect::<Vec<_>>()
    );
    eprintln!("{found} deleted names, {good} with their data");
    assert!(
        good > 0,
        "no deleted file's data came back from the journal"
    );
    // Without the option nothing deleted is listed.
    let rep = xfs::analyze(&mut im, FsOptions { deleted: false });
    assert!(rep.deleted.is_empty());
}
