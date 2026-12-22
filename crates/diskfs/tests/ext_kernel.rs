// SPDX-License-Identifier: GPL-3.0-or-later
//! Deleted files recovered through the jbd2 journal, and a volume that needs
//! journal recovery, on images written by the Linux kernel. The images come
//! from `ext-kernel-fixture.sh` (needs sudo to loop-mount); the test runs
//! when `DS_EXT_KERNEL_FIXTURE` names its output directory and is skipped
//! otherwise.

mod ext_common;

use std::fs;
use std::path::PathBuf;

use drivesalvage_discfs::{BadRanges, Recovery};
use ext_common::*;

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_EXT_KERNEL_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_EXT_KERNEL_FIXTURE (see tests/ext-kernel-fixture.sh)");
            None
        }
    }
}

#[test]
fn deleted_files_come_back_from_the_journal() {
    let Some(dir) = fixture() else { return };
    let src = dir.join("src");
    let mut tested = 0;
    for name in ["ext4", "ext3", "ext4k", "ext4inl"] {
        let img = dir.join(format!("{name}.img"));
        let Ok(list) = fs::read_to_string(dir.join(format!("{name}.deleted"))) else {
            continue;
        };
        let (rep, mut im) = analyze(&img, BadRanges::new(), true);
        assert!(
            rep.details
                .get("deleted_from_journal")
                .is_some_and(|n| n != "0"),
            "{name}: nothing from the journal\n{}",
            issues(&rep)
        );
        let del: Vec<&str> = list.lines().filter(|l| !l.is_empty()).collect();
        for p in &del {
            let e = rep
                .deleted
                .iter()
                .find(|e| e.path == *p)
                .unwrap_or_else(|| {
                    panic!(
                        "{name}: {p} not recovered; deleted: {:?}",
                        rep.deleted.iter().map(|e| &e.path).collect::<Vec<_>>()
                    )
                });
            assert_eq!(e.recovery, Some(Recovery::Good), "{name}: {p}");
            assert!(
                data(&mut im, e) == fs::read(src.join(&p[1..])).unwrap(),
                "{name}: {p} differs"
            );
        }
        let mut gone = del.clone();
        gone.push("/deep/a/b");
        check_tree(&rep, &mut im, &src, &gone);
        tested += 1;
    }
    assert!(tested > 0, "no fixture images in {}", dir.display());
}

#[test]
fn unclean_volume_is_replayed_in_memory() {
    let Some(dir) = fixture() else { return };
    let img = dir.join("crash.img");
    let oracle = dir.join("crash-replayed.img");
    if !img.exists() || !oracle.exists() {
        return;
    }
    let before = fs::read(&img).unwrap();
    let (rep, mut im) = analyze(&img, BadRanges::new(), false);
    assert!(
        issues(&rep).contains("not cleanly unmounted"),
        "{}",
        issues(&rep)
    );
    // e2fsck's replay is the reference: same tree, same sizes, same bytes.
    let (want, mut wim) = analyze(&oracle, BadRanges::new(), false);
    let ours: Vec<_> = rep
        .entries
        .iter()
        .map(|e| (&e.path, e.kind, e.size))
        .collect();
    let theirs: Vec<_> = want
        .entries
        .iter()
        .map(|e| (&e.path, e.kind, e.size))
        .collect();
    assert_eq!(ours, theirs);
    assert!(rep.summary.files > 100);
    for (a, b) in rep.entries.iter().zip(&want.entries) {
        if a.kind == drivesalvage_discfs::EntryKind::File {
            assert!(data(&mut im, a) == data(&mut wim, b), "{} differs", a.path);
        }
    }
    assert!(
        fs::read(&img).unwrap() == before,
        "the image must not change"
    );
}
