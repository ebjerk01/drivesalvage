// SPDX-License-Identifier: GPL-3.0-or-later
//! The XFS reader against volumes made by xfsprogs (`mkfs.xfs -p DIR`):
//! every listed file must extract byte-identically to the source for v5 and
//! v4, several block and directory block sizes, and every directory format;
//! a damaged superblock, directory blocks and inodes are worked around or
//! reported. Deleted files need the kernel: see `xfs_kernel`.

mod fs_common;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_discfs::{BadRanges, ByteRange, EntryKind, Severity, Status};
use drivesalvage_diskfs::{analyze_volume, probe_volume, xfs, FsKind, FsOptions, FsReport};
use fs_common::*;

/// `mkfs.xfs -p src` on a new 512 MiB image file.
fn build(name: &str, args: &[&str], many: usize) -> Option<(Tmp, PathBuf, PathBuf)> {
    let Some(mk) = tool("mkfs.xfs") else {
        eprintln!("skipped: mkfs.xfs (xfsprogs) is not installed");
        return None;
    };
    let t = tmp(name);
    let src = t.0.join("src");
    populate(&src, many);
    let img = t.0.join("vol.img");
    fs::File::create(&img).unwrap().set_len(512 << 20).unwrap();
    let mut a: Vec<&OsStr> = vec![
        OsStr::new("-q"),
        OsStr::new("-f"),
        OsStr::new("-p"),
        src.as_os_str(),
    ];
    a.extend(args.iter().map(OsStr::new));
    a.push(img.as_os_str());
    let out = std::process::Command::new(&mk).args(&a).output().unwrap();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        eprintln!("skipped: mkfs.xfs {args:?} refused: {err}");
        return None;
    }
    Some((t, src, img))
}

fn analyze(img: &Path, bad: BadRanges, deleted: bool) -> (FsReport, Img) {
    let mut i = open(img, bad);
    let r = xfs::analyze(&mut i, FsOptions { deleted });
    (r, i)
}

fn no_errors(rep: &FsReport) {
    assert!(
        rep.issues.iter().all(|i| i.severity == Severity::Info),
        "unexpected issues:\n{}",
        issues(rep)
    );
}

fn full(name: &str, args: &[&str], many: usize) -> Option<(Tmp, PathBuf, PathBuf)> {
    let (t, src, img) = build(name, args, many)?;
    let mut im = open(&img, BadRanges::new());
    assert_eq!(probe_volume(&mut im), Some(FsKind::Xfs));
    let rep = analyze_volume(&mut im, FsOptions::default()).unwrap();
    assert_eq!(rep.kind, FsKind::Xfs);
    no_errors(&rep);
    let n = check_tree(&rep, &mut im, &src, &[]);
    assert_eq!(n, source_files(&src).len());
    assert!(entry(&rep, "/tiny/link_fast")
        .notes
        .iter()
        .any(|n| n == "symlink -> ../tiny/one"));
    let slow = format!("symlink -> {}/target", "x".repeat(100));
    assert!(
        entry(&rep, "/tiny/link_slow").notes.contains(&slow),
        "{:?}",
        entry(&rep, "/tiny/link_slow").notes
    );
    assert!(!rep
        .entries
        .iter()
        .any(|e| e.path.starts_with("/lost+found-recovered")));
    Some((t, src, img))
}

#[test]
fn v5_default() {
    full("v5", &[], 150);
}

#[test]
fn v5_node_directory_and_btree_extents() {
    // 3000 names make a node directory; the 40-island sparse file has more
    // extents than fit in the inode (an extent B+tree).
    full("node", &[], 3000);
}

#[test]
fn v5_1k_blocks_and_big_directory_blocks() {
    full("1k", &["-b", "size=1024", "-n", "size=8192"], 600);
}

#[test]
fn v4_without_crcs() {
    full("v4", &["-m", "crc=0", "-n", "ftype=0"], 300);
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

#[test]
fn primary_superblock_lost_uses_a_secondary() {
    let Some((_t, src, img)) = build("sb", &[], 100) else {
        return;
    };
    smash(&img, 0, 512, 0);
    let (rep, mut im) = analyze(&img, BadRanges::new(), false);
    assert!(
        issues(&rep).contains("using the copy in AG 1"),
        "{}",
        issues(&rep)
    );
    check_tree(&rep, &mut im, &src, &[]);
    // The AG 0 free space header gone too: found by scanning.
    let b = fs::read(&img).unwrap();
    let _ = be32(&b, 0);
    smash(&img, 512, 512, 0);
    let mut im = open(&img, BadRanges::new());
    assert!(!xfs::probe(&mut im) || probe_volume(&mut im) == Some(FsKind::Xfs));
    let rep = xfs::analyze(&mut im, FsOptions::default());
    assert!(
        issues(&rep).contains("using the copy in AG"),
        "{}",
        issues(&rep)
    );
    check_tree(&rep, &mut im, &src, &[]);
}

#[test]
fn unreadable_directory_block_files_found_by_inode() {
    let Some((_t, src, img)) = build("dirblk", &[], 150) else {
        return;
    };
    // The block holding the names of /many (a leaf directory: its data block
    // starts with XDD3 or is a block directory XDB3).
    let hits = find_all(&img, b"file0042.bin");
    assert!(!hits.is_empty());
    let blk = hits[0] / 4096 * 4096;
    let (rep, mut im) = analyze(
        &img,
        BadRanges::from_ranges([ByteRange::new(blk, blk + 4096)]),
        false,
    );
    assert!(rep.entries.iter().any(|e| e.kind == EntryKind::Lost));
    let found: Vec<_> = rep
        .entries
        .iter()
        .filter(|e| e.path.starts_with("/lost+found-recovered/"))
        .collect();
    assert!(
        !found.is_empty(),
        "files of the lost block are found through the inode B+tree"
    );
    // Their data is intact and matches some source file.
    let srcs: Vec<Vec<u8>> = source_files(&src)
        .values()
        .map(|p| fs::read(p).unwrap())
        .collect();
    for e in found.iter().filter(|e| e.kind == EntryKind::File) {
        assert_eq!(e.status, Status::Intact);
        let d = data(&mut im, e);
        assert!(srcs.contains(&d), "{} matches no source file", e.path);
    }
}

#[test]
fn unrescued_data_is_damaged() {
    let Some((_t, src, img)) = build("data", &[], 50) else {
        return;
    };
    let want = fs::read(src.join("big/random.bin")).unwrap();
    let hit = find_all(&img, &want[8192..8192 + 4096])[0];
    let (rep, mut im) = analyze(
        &img,
        BadRanges::from_ranges([ByteRange::new(hit, hit + 4096)]),
        false,
    );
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
    assert_eq!(&got[12288..], &want[12288..]);
}

#[test]
fn unreadable_inode_is_unknown() {
    let Some((_t, _src, img)) = build("inode", &[], 50) else {
        return;
    };
    // Find the inode of /big/text.txt by its name in a short-form directory
    // entry, then the inode by its v3 number field.
    let (rep, _) = analyze(&img, BadRanges::new(), false);
    let e = entry(&rep, "/big/text.txt");
    let ino: u64 = e.notes[0].strip_prefix("inode ").unwrap().parse().unwrap();
    let b = fs::read(&img).unwrap();
    let mut pos = None;
    for p in (0..b.len() - 512).step_by(512) {
        if b[p..p + 2] == [0x49, 0x4e]
            && u64::from_be_bytes(b[p + 152..p + 160].try_into().unwrap()) == ino
        {
            pos = Some(p as u64);
        }
    }
    let pos = pos.expect("inode found");
    let (rep, _) = analyze(
        &img,
        BadRanges::from_ranges([ByteRange::new(pos, pos + 512)]),
        false,
    );
    assert!(entry(&rep, "/big/text.txt").is_unknown());
    assert!(rep.summary.intact_files > 50);
}
