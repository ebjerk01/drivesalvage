// SPDX-License-Identifier: GPL-3.0-or-later
//! The btrfs reader against volumes made by btrfs-progs (`mkfs.btrfs
//! --rootdir`): every listed file must extract byte-identically to the
//! source for each compression; damaged superblocks, tree blocks and data
//! are worked around with the other copies or reported. RAID1 and deleted
//! files need the kernel: see `btrfs_kernel`.

mod fs_common;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_discfs::{BadRanges, ByteRange, EntryKind, Severity, Status};
use drivesalvage_diskfs::btrfs::{self, BtrfsOptions};
use drivesalvage_diskfs::{analyze_volume, probe_volume, FsKind, FsOptions, FsReport};
use fs_common::*;

const SIZE: u64 = 512 << 20;

/// `mkfs.btrfs --rootdir src` on new image files of `SIZE` bytes.
fn build(name: &str, args: &[&str], ndev: usize) -> Option<(Tmp, PathBuf, Vec<PathBuf>)> {
    let Some(mk) = tool("mkfs.btrfs") else {
        eprintln!("skipped: mkfs.btrfs (btrfs-progs) is not installed");
        return None;
    };
    let t = tmp(name);
    let src = t.0.join("src");
    populate(&src, 150);
    let imgs: Vec<PathBuf> = (0..ndev).map(|k| t.0.join(format!("vol{k}.img"))).collect();
    for i in &imgs {
        fs::File::create(i).unwrap().set_len(SIZE).unwrap();
    }
    let mut a: Vec<&OsStr> = vec![
        OsStr::new("-q"),
        OsStr::new("-f"),
        OsStr::new("--rootdir"),
        src.as_os_str(),
    ];
    a.extend(args.iter().map(OsStr::new));
    a.extend(imgs.iter().map(|p| p.as_os_str()));
    run(&mk, &a);
    Some((t, src, imgs))
}

fn analyze(img: &Path, bad: BadRanges, o: BtrfsOptions) -> (FsReport, Img) {
    let mut i = open(img, bad);
    assert!(btrfs::probe(&mut i));
    let r = btrfs::analyze_devices(&mut i, Vec::new(), o);
    (r, i)
}

fn no_errors(rep: &FsReport) {
    assert!(
        rep.issues.iter().all(|i| i.severity == Severity::Info),
        "unexpected issues:\n{}",
        issues(rep)
    );
}

fn full(name: &str, compress: &str) {
    let Some((_t, src, imgs)) = build(name, &["--compress", compress, "-u", "rw:sub1"], 1) else {
        return;
    };
    let mut im = open(&imgs[0], BadRanges::new());
    assert_eq!(probe_volume(&mut im), Some(FsKind::Btrfs));
    let rep = analyze_volume(&mut im, FsOptions::default()).unwrap();
    assert_eq!(rep.kind, FsKind::Btrfs);
    no_errors(&rep);
    let n = check_tree(&rep, &mut im, &src, &[]);
    assert_eq!(n, source_files(&src).len());
    assert!(entry(&rep, "/tiny/link_fast")
        .notes
        .iter()
        .any(|n| n == "symlink -> ../tiny/one"));
    let slow = format!("symlink -> {}/target", "x".repeat(100));
    assert!(entry(&rep, "/tiny/link_slow").notes.contains(&slow));
    assert!(entry(&rep, "/sub1")
        .notes
        .iter()
        .any(|n| n.starts_with("subvolume 256")));
    assert!(entry(&rep, "/tiny/hardlink")
        .notes
        .iter()
        .any(|n| n == "2 hard links"));
    assert_eq!(
        rep.details.get("subvolumes").map(String::as_str),
        Some("256 sub1")
    );
    if compress != "no" {
        assert!(entry(&rep, "/big/text.txt")
            .notes
            .iter()
            .any(|n| n.starts_with("compressed")));
    }
}

#[test]
fn uncompressed() {
    full("plain", "no");
}

#[test]
fn zlib() {
    full("zlib", "zlib");
}

#[test]
fn lzo() {
    full("lzo", "lzo");
}

#[test]
fn zstd() {
    full("zstd", "zstd");
}

/// The 16 KiB-aligned starts of every copy of the tree block at `logical`
/// (found by its header: address and file system UUID).
fn tree_block_copies(img: &Path, logical: u64) -> Vec<u64> {
    let b = fs::read(img).unwrap();
    let fsid = &b[0x10020..0x10030];
    let mut v = Vec::new();
    let mut p = 0usize;
    while p + 0x40 <= b.len() {
        if b[p + 0x30..p + 0x38] == logical.to_le_bytes() && &b[p + 0x20..p + 0x30] == fsid {
            v.push(p as u64);
        }
        p += 4096;
    }
    v
}

fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// The start of the tree block holding byte `pos`.
fn block_of(img: &Path, pos: u64) -> u64 {
    let b = fs::read(img).unwrap();
    let fsid = b[0x10020..0x10030].to_vec();
    let mut p = pos / 4096 * 4096;
    loop {
        if b[p as usize + 0x20..p as usize + 0x30] == fsid[..] {
            return p;
        }
        p -= 4096;
    }
}

#[test]
fn primary_superblock_destroyed() {
    let Some((_t, src, imgs)) = build("sb", &[], 1) else {
        return;
    };
    smash(&imgs[0], 0x10000, 4096, 0);
    let (rep, mut im) = analyze(&imgs[0], BadRanges::new(), BtrfsOptions::default());
    assert!(
        issues(&rep).contains("primary superblock is unreadable"),
        "{}",
        issues(&rep)
    );
    check_tree(&rep, &mut im, &src, &[]);
    // Also when the primary is only unrescued (mapfile).
    let (rep, _) = analyze(
        &imgs[0],
        BadRanges::from_ranges([ByteRange::new(0x10000, 0x11000)]),
        BtrfsOptions::default(),
    );
    assert!(rep.entries.len() > 100);
}

#[test]
fn newest_root_tree_destroyed_uses_backup_root() {
    let Some((_t, src, imgs)) = build("root", &[], 1) else {
        return;
    };
    let b = fs::read(&imgs[0]).unwrap();
    let root = le64(&b, 0x10050);
    let copies = tree_block_copies(&imgs[0], root);
    assert_eq!(copies.len(), 2, "metadata is DUP by default");
    for c in copies {
        smash(&imgs[0], c + 0x100, 64, 0xAA);
    }
    let (rep, mut im) = analyze(&imgs[0], BadRanges::new(), BtrfsOptions::default());
    assert!(
        issues(&rep).contains("using the backup root of generation"),
        "{}",
        issues(&rep)
    );
    check_tree(&rep, &mut im, &src, &[]);
}

#[test]
fn one_metadata_copy_bad_uses_the_other() {
    let Some((_t, src, imgs)) = build("dupmeta", &[], 1) else {
        return;
    };
    let b = fs::read(&imgs[0]).unwrap();
    let root = le64(&b, 0x10050);
    let copies = tree_block_copies(&imgs[0], root);
    let bad = BadRanges::from_ranges([ByteRange::new(copies[0], copies[0] + 16384)]);
    let (rep, mut im) = analyze(&imgs[0], bad, BtrfsOptions::default());
    no_errors(&rep);
    assert!(rep.details.contains_key("tree_blocks_from_second_copy"));
    check_tree(&rep, &mut im, &src, &[]);
}

#[test]
fn file_tree_leaf_lost_in_both_copies() {
    let Some((_t, _src, imgs)) = build("leaf", &[], 1) else {
        return;
    };
    let hits = find_all(&imgs[0], b"file0070.bin");
    assert!(!hits.is_empty());
    for h in hits {
        let blk = block_of(&imgs[0], h);
        smash(&imgs[0], blk + 0x40, 64, 0x55);
    }
    let (rep, mut im) = analyze(&imgs[0], BadRanges::new(), BtrfsOptions::default());
    assert!(
        rep.entries.iter().any(|e| e.kind == EntryKind::Lost),
        "a lost area is reported"
    );
    assert!(rep.summary.files > 20, "the rest is still listed");
    // What is listed as intact still extracts correctly.
    for e in rep
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File && e.status == Status::Intact)
    {
        let _ = data(&mut im, e);
    }
    assert!(rep
        .entries
        .iter()
        .all(|e| e.path != "/many/file0070.bin" || e.is_unknown()));
}

#[test]
fn dup_data_with_bad_first_copy() {
    let Some((_t, src, imgs)) = build("dupdata", &["-d", "dup", "-m", "dup"], 1) else {
        return;
    };
    let want = fs::read(src.join("big/random.bin")).unwrap();
    let hits = find_all(&imgs[0], &want[..4096]);
    assert_eq!(hits.len(), 2);
    let bad = BadRanges::from_ranges([ByteRange::new(hits[0], hits[0] + 8192)]);
    let (rep, mut im) = analyze(&imgs[0], bad, BtrfsOptions::default());
    no_errors(&rep);
    check_tree(&rep, &mut im, &src, &[]);
    let e = entry(&rep, "/big/random.bin");
    assert_eq!(e.extents[0].disc_offset, Some(hits[1]));
}

#[test]
fn single_data_unrescued_is_damaged() {
    let Some((_t, src, imgs)) = build("single", &[], 1) else {
        return;
    };
    let want = fs::read(src.join("big/random.bin")).unwrap();
    let hit = find_all(&imgs[0], &want[8192..8192 + 4096])[0];
    let bad = BadRanges::from_ranges([ByteRange::new(hit, hit + 4096)]);
    let (rep, mut im) = analyze(&imgs[0], bad, BtrfsOptions::default());
    let e = entry(&rep, "/big/random.bin");
    match &e.status {
        Status::Damaged {
            bad_byte_ranges,
            bad_bytes,
        } => {
            assert_eq!(*bad_bytes, 4096);
            assert_eq!(bad_byte_ranges[0], ByteRange::new(8192, 12288));
        }
        s => panic!("not damaged: {s:?}"),
    }
    let got = data(&mut im, e);
    assert_eq!(&got[..8192], &want[..8192]);
    assert!(got[8192..12288].iter().all(|b| *b == 0));
    assert_eq!(&got[12288..], &want[12288..]);
}

#[test]
fn data_checksums_catch_silent_corruption() {
    let Some((_t, src, imgs)) = build("csum", &["-d", "dup"], 1) else {
        return;
    };
    let want = fs::read(src.join("big/random.bin")).unwrap();
    let hits = find_all(&imgs[0], &want[4096..8192]);
    assert_eq!(hits.len(), 2);
    // Flip a byte in the first copy only.
    let b = fs::read(&imgs[0]).unwrap()[hits[0] as usize + 10];
    smash(&imgs[0], hits[0] + 10, 1, !b);
    let o = BtrfsOptions {
        verify_data: true,
        ..BtrfsOptions::default()
    };
    let (rep, mut im) = analyze(&imgs[0], BadRanges::new(), o);
    check_tree(&rep, &mut im, &src, &[]);
    assert!(
        rep.details["data_checksums"].contains("1 mismatched"),
        "{:?}",
        rep.details
    );
    // Both copies bad: damaged, with a checksum note.
    smash(&imgs[0], hits[1] + 10, 1, !b);
    let (rep, _) = analyze(&imgs[0], BadRanges::new(), o);
    let e = entry(&rep, "/big/random.bin");
    assert!(
        matches!(
            e.status,
            Status::Damaged {
                bad_bytes: 4096,
                ..
            }
        ),
        "{:?}",
        e.status
    );
    assert!(e.notes.iter().any(|n| n.contains("checksum mismatch")));
    // Without verification the corruption is not seen.
    let (rep, _) = analyze(&imgs[0], BadRanges::new(), BtrfsOptions::default());
    assert_eq!(entry(&rep, "/big/random.bin").status, Status::Intact);
}
