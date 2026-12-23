// SPDX-License-Identifier: GPL-3.0-or-later
//! The APFS reader against containers written by the test writer
//! (`apfs_common`) and checked by libfsapfs' `fsapfsinfo` as a black box,
//! and against empty containers made by apfsprogs' `mkapfs`: listing, data,
//! sparse files, symlinks, a two-level tree, and damage (block 0, a tree
//! leaf, file data).

mod apfs_common;
mod fs_common;

use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use apfs_common::{build, Node, BS};
use drivesalvage_discfs::{BadRanges, ByteRange, EntryKind, Severity, Status};
use drivesalvage_diskfs::{analyze_volume, apfs, probe_volume, FsKind, FsOptions, FsReport};
use fs_common::*;

/// (path, node) of the tree, and (path, bytes) of every regular file.
type Sample = (Vec<(String, Node)>, Vec<(String, Vec<u8>)>);

/// The test tree: (path, bytes) of every regular file, plus the tree.
fn sample(many: usize) -> Sample {
    let mut r = Rng(42);
    let mut files = Vec::new();
    let mut many_dir = Vec::new();
    for i in 0..many {
        let n = r.below(9000) as usize;
        let d = r.bytes(n);
        files.push((format!("/many/f{i:04}.bin"), d.clone()));
        many_dir.push((format!("f{i:04}.bin"), Node::File(d)));
    }
    let big = r.bytes(300_017);
    let island = r.bytes(5000);
    let mut sparse = vec![0u8; 10 * BS];
    sparse[3 * BS..3 * BS + 5000].copy_from_slice(&island);
    sparse[8 * BS..8 * BS + 5000].copy_from_slice(&island);
    sparse.truncate(9 * BS + 100);
    files.push(("/big/random.bin".into(), big.clone()));
    files.push(("/big/sparse.bin".into(), sparse.clone()));
    files.push(("/empty.txt".into(), Vec::new()));
    files.push(("/日本語.txt".into(), b"hello\n".to_vec()));
    let tree = vec![
        ("many".to_string(), Node::Dir(many_dir)),
        (
            "big".to_string(),
            Node::Dir(vec![
                ("random.bin".into(), Node::File(big)),
                (
                    "sparse.bin".into(),
                    Node::Sparse(
                        9 * BS as u64 + 100,
                        vec![(3 * BS as u64, island.clone()), (8 * BS as u64, island)],
                    ),
                ),
                ("link".into(), Node::Link("../empty.txt".into())),
            ]),
        ),
        ("empty.txt".to_string(), Node::File(Vec::new())),
        ("日本語.txt".to_string(), Node::File(b"hello\n".to_vec())),
        (
            "deep".to_string(),
            Node::Dir(vec![(
                "a".into(),
                Node::Dir(vec![("b".into(), Node::Dir(vec![]))]),
            )]),
        ),
    ];
    (tree, files)
}

fn write_img(t: &Tmp, bytes: &[u8]) -> std::path::PathBuf {
    let p = t.0.join("c.img");
    fs::write(&p, bytes).unwrap();
    p
}

fn check(rep: &FsReport, img: &mut Img, files: &[(String, Vec<u8>)]) {
    for (p, want) in files {
        let e = entry(rep, p);
        assert_eq!(e.status, Status::Intact, "{p}");
        assert_eq!(e.size, Some(want.len() as u64), "{p}");
        assert!(data(img, e) == *want, "{p} differs");
    }
    let n = rep
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .count();
    assert_eq!(n, files.len());
}

#[test]
fn synthetic_container_reads_back() {
    for (many, ci) in [(20, false), (400, true)] {
        let (tree, files) = sample(many);
        let t = tmp("apfs");
        let img = write_img(&t, &build(&tree, "Synth", ci));
        let mut im = open(&img, BadRanges::new());
        assert_eq!(probe_volume(&mut im), Some(FsKind::Apfs));
        let rep = analyze_volume(&mut im, FsOptions::default()).unwrap();
        assert!(
            rep.issues.iter().all(|i| i.severity == Severity::Info),
            "{}",
            issues(&rep)
        );
        assert_eq!(rep.label.as_deref(), Some("Synth"));
        check(&rep, &mut im, &files);
        assert!(entry(&rep, "/big/link")
            .notes
            .iter()
            .any(|n| n == "symlink -> ../empty.txt"));
        assert_eq!(entry(&rep, "/deep/a/b").kind, EntryKind::Directory);
        if many > 100 {
            assert!(
                rep.details["tree_nodes"].parse::<u64>().unwrap() > 2,
                "a two-level tree"
            );
        }
        oracle(&img, &rep);
    }
}

/// libfsapfs lists the same paths (when installed).
fn oracle(img: &Path, rep: &FsReport) {
    let Some(info) = tool("fsapfsinfo") else {
        eprintln!("note: fsapfsinfo (libfsapfs-utils) not installed; oracle skipped");
        return;
    };
    let out = std::process::Command::new(info)
        .args([OsStr::new("-H"), img.as_os_str()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "fsapfsinfo failed: {}{text}",
        String::from_utf8_lossy(&out.stderr)
    );
    for e in &rep.entries {
        assert!(
            text.lines()
                .any(|l| l.trim_end() == e.path || l.ends_with(&e.path)),
            "fsapfsinfo does not list {}:\n{text}",
            e.path
        );
    }
    // A lookup by path goes through the name hashes; the size must agree.
    let out = std::process::Command::new(tool("fsapfsinfo").unwrap())
        .args([
            OsStr::new("-F"),
            OsStr::new("/big/random.bin"),
            img.as_os_str(),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("300017"),
        "fsapfsinfo -F: {text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn block_zero_lost_uses_the_descriptor_copy() {
    let (tree, files) = sample(20);
    let t = tmp("apfs0");
    let img = write_img(&t, &build(&tree, "Synth", false));
    let mut im = open(&img, BadRanges::from_ranges([ByteRange::new(0, BS as u64)]));
    assert!(apfs::probe(&mut im));
    let rep = analyze_volume(&mut im, FsOptions::default()).unwrap();
    check(&rep, &mut im, &files);
}

#[test]
fn unreadable_tree_leaf_and_data() {
    let (tree, files) = sample(400);
    let t = tmp("apfs1");
    let bytes = build(&tree, "Synth", false);
    let img = write_img(&t, &bytes);
    // Block 12 is the third leaf of the two-level tree (files of /many);
    // the big file's data is found by content.
    let big = &files.iter().find(|f| f.0 == "/big/random.bin").unwrap().1;
    let at = find_all(&img, &big[BS..2 * BS])[0];
    let bad = BadRanges::from_ranges([
        ByteRange::new(12 * BS as u64, 13 * BS as u64),
        ByteRange::new(at, at + BS as u64),
    ]);
    let mut im = open(&img, bad);
    let rep = analyze_volume(&mut im, FsOptions::default()).unwrap();
    assert!(
        issues(&rep).contains("file-system tree node(s) unreadable"),
        "{}",
        issues(&rep)
    );
    match &entry(&rep, "/big/random.bin").status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => assert_eq!(bad_byte_ranges[0], ByteRange::new(BS as u64, 2 * BS as u64)),
        s => panic!("{s:?}"),
    }
    // The rest still reads; what the lost leaf described is missing or unknown.
    let intact = rep
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File && e.status == Status::Intact)
        .count();
    assert!(intact > 100, "{intact}");
}

#[test]
fn mkapfs_empty_container() {
    let Some(mk) = tool("mkapfs") else {
        eprintln!("skipped: mkapfs (apfsprogs) is not installed");
        return;
    };
    let t = tmp("mkapfs");
    let img = t.0.join("e.img");
    fs::File::create(&img).unwrap().set_len(64 << 20).unwrap();
    run(
        &mk,
        &[OsStr::new("-L"), OsStr::new("Empty Vol"), img.as_os_str()],
    );
    let mut im = open(&img, BadRanges::new());
    assert_eq!(probe_volume(&mut im), Some(FsKind::Apfs));
    let rep = analyze_volume(&mut im, FsOptions { deleted: true }).unwrap();
    assert!(
        rep.issues.iter().all(|i| i.severity == Severity::Info),
        "{}",
        issues(&rep)
    );
    assert_eq!(rep.label.as_deref(), Some("Empty Vol"));
    assert!(rep.entries.is_empty());
}
