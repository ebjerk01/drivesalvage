// SPDX-License-Identifier: GPL-3.0-or-later
//! The ext2/3/4 reader against volumes made by e2fsprogs: every listed file
//! must extract byte-identically to the source, for each version, block size
//! and feature set; deleted files (debugfs rm) come back; damaged metadata
//! (unreadable or zeroed superblock, inode tables, directory blocks) is
//! reported and worked around.

mod ext_common;

use std::fs;

use drivesalvage_discfs::{BadRanges, ByteRange, EntryKind, Recovery, Severity, Status};
use drivesalvage_diskfs::{ext, FsKind};
use drivesalvage_image::mapfile::Mapfile;
use ext_common::*;

fn build(
    name: &str,
    args: &[&str],
    c: Content,
    size: &str,
) -> Option<(Tmp, std::path::PathBuf, std::path::PathBuf)> {
    tool("mke2fs")?;
    let t = tmp(name);
    let src = t.0.join("src");
    populate(&src, c);
    let img = t.0.join("vol.img");
    mkfs(&src, &img, args, size);
    Some((t, src, img))
}

fn full(name: &str, args: &[&str], c: Content, kind: FsKind) {
    let Some((_t, src, img)) = build(name, args, c, "128M") else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    let (rep, mut im) = analyze(&img, BadRanges::new(), false);
    assert_eq!(rep.kind, kind);
    assert!(
        rep.issues.iter().all(|i| i.severity == Severity::Info),
        "unexpected issues:\n{}",
        issues(&rep)
    );
    let n = check_tree(&rep, &mut im, &src, &[]);
    assert_eq!(n, source_files(&src).len());
    assert_eq!(rep.summary.damaged_files + rep.summary.unknown_files, 0);
    let links: Vec<_> = rep
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Symlink)
        .collect();
    assert_eq!(links.len(), 2);
    assert!(links
        .iter()
        .any(|e| e.notes.iter().any(|n| n == "symlink -> ../tiny/one")));
    let slow = format!("symlink -> {}/target", "x".repeat(100));
    assert!(
        links.iter().any(|e| e.notes.contains(&slow)),
        "slow symlink target"
    );
}

#[test]
fn ext4_default_4k() {
    full("ext4", &["-t", "ext4"], Content::default(), FsKind::Ext4);
}

#[test]
fn ext4_1k_64bit_metadata_csum_depth2_extents() {
    full(
        "ext4k",
        &["-t", "ext4", "-b", "1024", "-O", "64bit,metadata_csum"],
        Content::default(),
        FsKind::Ext4,
    );
}

#[test]
fn ext3_1k_block_maps() {
    full(
        "ext3",
        &["-t", "ext3", "-b", "1024"],
        Content::default(),
        FsKind::Ext3,
    );
}

#[test]
fn ext2_1k_triple_indirect() {
    full(
        "ext2",
        &["-t", "ext2", "-b", "1024"],
        Content::default(),
        FsKind::Ext2,
    );
}

#[test]
fn ext2_4k_no_sparse_super() {
    full(
        "ext2ns",
        &[
            "-t",
            "ext2",
            "-O",
            "^sparse_super,^dir_index,^resize_inode",
            "-N",
            "4000",
        ],
        Content::default(),
        FsKind::Ext2,
    );
}

#[test]
fn ext4_64k_blocks() {
    // 64 KiB blocks: directory record lengths of 65536 are stored as 0.
    full(
        "b64k",
        &["-t", "ext4", "-b", "65536"],
        Content::default(),
        FsKind::Ext4,
    );
}

#[test]
fn ext4_inline_data() {
    let c = Content {
        trailing_hole: false,
        ..Content::default()
    };
    full(
        "inl",
        &["-t", "ext4", "-O", "inline_data", "-I", "256"],
        c,
        FsKind::Ext4,
    );
}

#[test]
fn ext4_meta_bg_and_no_flex_bg() {
    full(
        "metabg",
        &[
            "-t",
            "ext4",
            "-b",
            "1024",
            "-O",
            "meta_bg,^resize_inode,^flex_bg",
        ],
        Content::default(),
        FsKind::Ext4,
    );
}

#[test]
fn ext4_bigalloc() {
    full(
        "bigalloc",
        &["-t", "ext4", "-O", "bigalloc", "-C", "16384"],
        Content::default(),
        FsKind::Ext4,
    );
}

#[test]
fn deleted_by_debugfs_come_back() {
    let del = [
        "/many/file010.bin",
        "/big/large.bin",
        "/unicode/日本語のファイル.dat",
        "/sparse/islands.bin",
        "/sparse/far.bin",
    ];
    for (name, args) in [
        ("del2", &["-t", "ext2", "-b", "1024"][..]),
        ("del4", &["-t", "ext4"][..]),
        (
            "del4k",
            &["-t", "ext4", "-b", "1024", "-O", "metadata_csum"][..],
        ),
    ] {
        if tool("debugfs").is_none() {
            eprintln!("skipped: debugfs is not installed");
            return;
        }
        let Some((_t, src, img)) = build(name, args, Content::default(), "128M") else {
            eprintln!("skipped: mke2fs is not installed");
            return;
        };
        for p in del {
            debugfs(&img, &format!("rm {p}"), true);
        }
        // Without the option, deleted files are not listed.
        let (rep, _) = analyze(&img, BadRanges::new(), false);
        assert!(rep.deleted.is_empty());
        let (rep, mut im) = analyze(&img, BadRanges::new(), true);
        for p in del {
            assert!(
                !rep.entries.iter().any(|e| e.path == p),
                "{name}: {p} still listed as live"
            );
            let e = rep.deleted.iter().find(|e| e.path == p).unwrap_or_else(|| {
                panic!(
                    "{name}: deleted {p} not found; deleted: {:?}",
                    rep.deleted.iter().map(|e| &e.path).collect::<Vec<_>>()
                )
            });
            assert!(e.deleted);
            assert_eq!(e.recovery, Some(Recovery::Good), "{name}: {p}");
            assert!(
                data(&mut im, e) == fs::read(src.join(&p[1..])).unwrap(),
                "{name}: {p} differs"
            );
        }
        // The rest is untouched.
        let gone: Vec<&str> = del.to_vec();
        check_tree(&rep, &mut im, &src, &gone);
    }
}

#[test]
fn primary_superblock_zeroed_or_unreadable() {
    let Some((_t, src, img)) = build(
        "sb",
        &["-t", "ext4", "-b", "1024"],
        Content::default(),
        "128M",
    ) else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    // Unrescued.
    let bad = BadRanges::from_ranges([ByteRange::new(1024, 2048)]);
    let (rep, mut im) = analyze(&img, bad, false);
    assert!(
        issues(&rep).contains("using the backup in block group 1"),
        "{}",
        issues(&rep)
    );
    check_tree(&rep, &mut im, &src, &[]);
    // Zeroed on the medium.
    let mut b = fs::read(&img).unwrap();
    b[1024..2048].fill(0);
    fs::write(&img, &b).unwrap();
    let (rep, mut im) = analyze(&img, BadRanges::new(), false);
    assert_eq!(
        rep.details.get("superblock").map(String::as_str),
        Some("backup in group 1 (byte 8389632)")
    );
    check_tree(&rep, &mut im, &src, &[]);
    assert_eq!(ext::kind(&mut im), Some(FsKind::Ext4));
}

#[test]
fn damaged_inode_table_from_a_mapfile() {
    let Some((_t, src, img)) = build("itab", &["-t", "ext4"], Content::default(), "128M") else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    if tool("debugfs").is_none() {
        return;
    }
    let blk = inode_block(&img, "/many/file100.bin");
    let size = fs::metadata(&img).unwrap().len();
    // A GNU ddrescue mapfile with that one 4 KiB block not rescued.
    let text = format!(
        "# Mapfile. Created by test\n0x0 +\n0x0 0x{:x} +\n0x{:x} 0x1000 -\n0x{:x} 0x{:x} +\n",
        blk * 4096,
        blk * 4096,
        blk * 4096 + 4096,
        size - blk * 4096 - 4096
    );
    let map = Mapfile::parse(&text).expect("mapfile");
    let bad = BadRanges::from_mapfile(&map, 0);
    let (rep, mut im) = analyze(&img, bad, false);
    assert!(
        issues(&rep).contains("inode table unreadable"),
        "{}",
        issues(&rep)
    );
    let unknown: Vec<_> = rep.entries.iter().filter(|e| e.is_unknown()).collect();
    // 16 inodes of 256 bytes share the block.
    assert!(
        !unknown.is_empty() && unknown.len() <= 16,
        "{} unknown",
        unknown.len()
    );
    assert!(unknown.iter().any(|e| e.path == "/many/file100.bin"));
    let files = source_files(&src);
    let mut ok = 0;
    for e in rep
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File && !e.is_unknown())
    {
        assert_eq!(e.status, Status::Intact, "{}", e.path);
        assert!(
            data(&mut im, e) == fs::read(&files[&e.path]).unwrap(),
            "{}",
            e.path
        );
        ok += 1;
    }
    assert_eq!(ok + unknown.len(), files.len());
}

#[test]
fn unreadable_directory_block_lists_files_as_lost() {
    let c = Content::default();
    let Some((_t, src, img)) = build(
        "dirblk",
        &["-t", "ext4", "-b", "1024", "-O", "^dir_index"],
        c,
        "128M",
    ) else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    if tool("debugfs").is_none() {
        return;
    }
    let blk = first_block(&img, "/many");
    let bad = BadRanges::from_ranges([ByteRange::new(blk * 1024, blk * 1024 + 1024)]);
    let (rep, mut im) = analyze(&img, bad, false);
    assert!(rep
        .entries
        .iter()
        .any(|e| e.kind == EntryKind::Lost && e.path.starts_with("/many/<")));
    let lost: Vec<_> = rep
        .entries
        .iter()
        .filter(|e| e.path.starts_with(&format!("/{}/#", ext::LOST_DIR)))
        .collect();
    assert!(!lost.is_empty());
    // Every recovered file is one of /many's, byte for byte.
    let files = source_files(&src);
    let many: Vec<Vec<u8>> = files
        .iter()
        .filter(|(p, _)| p.starts_with("/many/"))
        .map(|(_, f)| fs::read(f).unwrap())
        .collect();
    for e in &lost {
        assert!(e.reconstructed);
        let d = data(&mut im, e);
        assert!(many.contains(&d), "{} is not one of /many's files", e.path);
    }
    let listed_many = rep
        .entries
        .iter()
        .filter(|e| e.path.starts_with("/many/file"))
        .count();
    assert_eq!(listed_many + lost.len(), many.len());
}

#[test]
fn unreadable_root_still_lists_the_tree() {
    let Some((_t, src, img)) = build("root", &["-t", "ext4"], Content::default(), "128M") else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    if tool("debugfs").is_none() {
        return;
    }
    let blk = first_block(&img, "/");
    let bad = BadRanges::from_ranges([ByteRange::new(blk * 4096, blk * 4096 + 4096)]);
    let (rep, mut im) = analyze(&img, bad, false);
    let all: Vec<Vec<u8>> = source_files(&src)
        .values()
        .map(|f| fs::read(f).unwrap())
        .collect();
    let mut n = 0;
    for e in rep.entries.iter().filter(|e| e.kind == EntryKind::File) {
        assert!(
            e.path.starts_with(&format!("/{}/", ext::LOST_DIR)),
            "{}",
            e.path
        );
        assert!(all.contains(&data(&mut im, e)), "{}", e.path);
        n += 1;
    }
    assert_eq!(n, all.len(), "every file found again");
    // The deep tree keeps its shape under its lost top folder.
    assert!(rep
        .entries
        .iter()
        .any(|e| e.path.ends_with("/d28/d29/leaf.txt")));
}

#[test]
fn damaged_file_data_is_reported_per_byte() {
    let Some((_t, src, img)) = build("data", &["-t", "ext4"], Content::default(), "128M") else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    if tool("debugfs").is_none() {
        return;
    }
    let blk = first_block(&img, "/big/large.bin");
    let at = (blk + 3) * 4096;
    let bad = BadRanges::from_ranges([ByteRange::new(at, at + 8192)]);
    let (rep, mut im) = analyze(&img, bad, false);
    let e = rep
        .entries
        .iter()
        .find(|e| e.path == "/big/large.bin")
        .unwrap();
    match &e.status {
        Status::Damaged {
            bad_byte_ranges,
            bad_bytes,
        } => {
            assert_eq!(*bad_bytes, 8192);
            assert_eq!(bad_byte_ranges, &vec![ByteRange::new(3 * 4096, 5 * 4096)]);
        }
        s => panic!("{s:?}"),
    }
    let mut want = fs::read(src.join("big/large.bin")).unwrap();
    want[3 * 4096..5 * 4096].fill(0);
    assert!(data(&mut im, e) == want);
}

#[test]
fn checksum_mismatch_is_reported_not_fatal() {
    let Some((_t, src, img)) = build(
        "csum",
        &["-t", "ext4", "-O", "metadata_csum"],
        Content::default(),
        "128M",
    ) else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    if tool("debugfs").is_none() {
        return;
    }
    let blk = inode_block(&img, "/tiny/one");
    let out = debugfs(&img, "imap /tiny/one", false);
    let off = out
        .split("offset 0x")
        .nth(1)
        .and_then(|s| {
            u64::from_str_radix(
                s.split(|c: char| !c.is_ascii_hexdigit()).next().unwrap(),
                16,
            )
            .ok()
        })
        .unwrap();
    let mut b = fs::read(&img).unwrap();
    // Flip a bit of the access time: harmless, but the checksum breaks.
    b[(blk * 4096 + off + 8) as usize] ^= 1;
    fs::write(&img, &b).unwrap();
    let (rep, mut im) = analyze(&img, BadRanges::new(), false);
    assert!(
        issues(&rep).contains("inode checksum mismatch"),
        "{}",
        issues(&rep)
    );
    check_tree(&rep, &mut im, &src, &[]);
}

#[test]
fn unknown_incompat_feature_is_refused_cleanly() {
    let Some((_t, _src, img)) = build(
        "feat",
        &["-t", "ext4", "-O", "^metadata_csum"],
        Content::default(),
        "64M",
    ) else {
        eprintln!("skipped: mke2fs is not installed");
        return;
    };
    let mut b = fs::read(&img).unwrap();
    b[1024 + 0x63] |= 0x80; // incompat bit 31
    fs::write(&img, &b).unwrap();
    let (rep, _) = analyze(&img, BadRanges::new(), false);
    assert!(rep.entries.is_empty());
    assert!(
        issues(&rep).contains("unknown incompat 0x80000000"),
        "{}",
        issues(&rep)
    );
    assert_eq!(rep.issues[0].severity, Severity::Error);
}
