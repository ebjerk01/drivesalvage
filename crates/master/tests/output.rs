// SPDX-License-Identifier: GPL-3.0-or-later
//! Writing image files (ISO and BIN/CUE) and reading a tree from disk: output
//! safety rules, progress, read-back through the file and the formats crate.
//!
//! Provenance: our own tests.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use drivesalvage_discfs::{BadRanges, DiscImage};
use drivesalvage_master::{
    plan, MasterError, Node, Options, Plan, Progress, ScanOptions, Source, Tree, UdfRevision,
};

fn opts() -> Options {
    let mut o = Options::new(t(T0));
    o.rock_ridge = true;
    o.joliet = true;
    o.udf = Some(UdfRevision::V250);
    o
}

fn write(p: &Plan, out: &Path, force: bool) -> Result<Vec<Progress>, MasterError> {
    let mut seen = Vec::new();
    p.write_iso(out, force, &mut |x| seen.push(x))?;
    Ok(seen)
}

/// Read an image file back with the reader and compare it with the tree.
fn read_back(path: &Path, tree: &Tree, o: &Options) {
    let f = fs::File::open(path).unwrap();
    let mut img = DiscImage::new(f, 0, BadRanges::new()).unwrap();
    let v = views(&mut img);
    assert_clean(&v);
    let w = wants(tree);
    let iso = v.iso.unwrap();
    compare(
        &mut img,
        iso.primary.as_ref().unwrap(),
        &w,
        View::RockRidge,
        &[],
    );
    if o.joliet {
        compare(
            &mut img,
            iso.joliet.as_ref().unwrap(),
            &w,
            View::Joliet,
            &[],
        );
    }
    compare(
        &mut img,
        v.udf.unwrap().tree.as_ref().unwrap(),
        &w,
        View::Udf,
        &[],
    );
}

#[test]
fn write_iso_progress_force_and_no_leftovers() {
    let dir = TempDir::new("out");
    let tree = sample_tree();
    let o = opts();
    let p = plan(&tree, &o).unwrap();
    let out = dir.path().join("x.iso");
    let prog = write(&p, &out, false).unwrap();
    assert_eq!(fs::metadata(&out).unwrap().len(), p.size_bytes());
    read_back(&out, &tree, &o);
    assert!(!prog.is_empty());
    assert!(prog.windows(2).all(|w| w[0].done <= w[1].done));
    let last = prog.last().unwrap();
    assert_eq!((last.done, last.total), (p.size_bytes(), p.size_bytes()));
    // Never overwritten without force.
    let before = fs::read(&out).unwrap();
    let mut o2 = o.clone();
    o2.ids.volume = "OTHER".into();
    let p2 = plan(&tree, &o2).unwrap();
    assert!(matches!(
        write(&p2, &out, false),
        Err(MasterError::Refused(_))
    ));
    assert!(fs::read(&out).unwrap() == before);
    write(&p2, &out, true).unwrap();
    assert!(fs::read(&out).unwrap() != before);
    // Nothing but the image is left in the directory.
    let names: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["x.iso"]);
}

#[test]
fn bin_cue_mode1_read_back() {
    let dir = TempDir::new("cue");
    let tree = sample_tree();
    let o = opts();
    let p = plan(&tree, &o).unwrap();
    let cue = dir.path().join("disc.cue");
    let w = p.write_cue(&cue, false, &mut |_| {}).unwrap();
    let bin = Plan::bin_path(&cue);
    assert_eq!(w.outputs.len(), 2);
    assert_eq!(fs::metadata(&bin).unwrap().len(), p.sectors() * 2352);
    let text = fs::read_to_string(&cue).unwrap();
    assert!(text.contains("FILE \"disc.bin\" BINARY"), "{text}");
    assert!(text.contains("TRACK 01 MODE1/2352"), "{text}");
    assert!(text.contains("INDEX 01 00:00:00"), "{text}");
    // Through the formats crate: every sector is a verified Mode 1 sector
    // with the right address, carrying the ISO image's bytes.
    let image = drivesalvage_formats::open(&cue).unwrap();
    assert_eq!(image.format, drivesalvage_formats::Format::Cue);
    let mut src = image.source().unwrap();
    let iso = {
        let mut v = Vec::new();
        p.write_to(&mut v, &mut |_| {}).unwrap();
        v
    };
    use drivesalvage_formats::SectorSource;
    for lba in 0..p.sectors() as i64 {
        let s = src.read(lba).unwrap();
        let drivesalvage_formats::Content::Raw(raw) = s.content else {
            panic!("sector {lba} not stored");
        };
        let info = drivesalvage_cdsector::analyze(&raw);
        assert_eq!(
            info.integrity,
            drivesalvage_cdsector::Integrity::Verified,
            "{lba}"
        );
        assert_eq!(info.mode, Some(drivesalvage_cdsector::Mode::Mode1));
        assert_eq!(info.msf, drivesalvage_cdsector::Msf::from_lba(lba as _));
        let u = lba as usize * 2048;
        assert!(raw[16..2064] == iso[u..u + 2048], "sector {lba}");
    }
    // Existing outputs are refused without force, both of them.
    fs::remove_file(&cue).unwrap();
    assert!(matches!(
        p.write_cue(&cue, false, &mut |_| {}),
        Err(MasterError::Refused(_))
    ));
    assert!(!cue.exists());
}

#[cfg(unix)]
fn set_mtime(p: &Path, secs: i64) {
    let f = fs::File::open(p).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))
        .unwrap();
}

#[cfg(unix)]
#[test]
fn tree_from_directory() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let tmp = TempDir::new("scan");
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub/deeper")).unwrap();
    fs::write(src.join("a.txt"), noise(1, 5000)).unwrap();
    fs::write(src.join("sub/b.bin"), noise(2, 70_000)).unwrap();
    fs::write(src.join("sub/deeper/empty"), b"").unwrap();
    fs::write(src.join(".hidden"), b"secret-ish").unwrap();
    fs::write(src.join("big"), noise(3, 100_000)).unwrap();
    fs::hard_link(src.join("a.txt"), src.join("sub/a-again.txt")).unwrap();
    symlink("a.txt", src.join("link")).unwrap();
    symlink("sub", src.join("dirlink")).unwrap();
    symlink("nowhere", src.join("dangling")).unwrap();
    fs::set_permissions(src.join("sub/b.bin"), fs::Permissions::from_mode(0o750)).unwrap();
    for (i, p) in [
        "a.txt",
        "sub/b.bin",
        "sub/deeper/empty",
        "big",
        ".hidden",
        "sub/deeper",
        "sub",
    ]
    .iter()
    .enumerate()
    {
        set_mtime(&src.join(p), T0 + 100 * i as i64);
    }

    let scan = Tree::from_dir(&src, &ScanOptions::default()).unwrap();
    let tr = &scan.tree;
    assert!(matches!(tr.get("link"), Some(Node::Symlink(s)) if s.target == "a.txt"));
    assert!(matches!(tr.get("dirlink"), Some(Node::Symlink(_))));
    assert!(tr.get(".hidden").is_some());
    let (Some(Node::File(a)), Some(Node::File(b))) = (tr.get("a.txt"), tr.get("sub/a-again.txt"))
    else {
        panic!()
    };
    assert!(
        a.link.is_some() && a.link == b.link,
        "hard links are grouped"
    );
    match tr.get("sub/b.bin") {
        Some(Node::File(f)) => {
            assert_eq!(f.meta.mode, 0o750);
            assert_eq!(f.meta.mtime.secs, T0 + 100);
            assert!(matches!(f.source, Source::Path(_)));
        }
        _ => panic!(),
    }

    // Written and read back: contents come from the files on disk.
    let o = opts();
    let p = plan(tr, &o).unwrap();
    // Hard links share one data extent.
    assert_eq!(p.summary().files, 6);
    let out = tmp.path().join("img.iso");
    write(&p, &out, false).unwrap();
    read_back(&out, tr, &o);
    // Outputs inside the source tree, or onto an input, are refused.
    for bad in [
        src.join("inside.iso"),
        src.join("sub/x.iso"),
        src.join("a.txt"),
    ] {
        assert!(
            matches!(write(&p, &bad, true), Err(MasterError::Refused(_))),
            "{}",
            bad.display()
        );
    }
    assert!(!src.join("inside.iso").exists());
    assert_eq!(fs::read(src.join("a.txt")).unwrap(), noise(1, 5000));

    // A file that changes size after the scan fails the write.
    fs::write(src.join("big"), noise(3, 100_001)).unwrap();
    let out2 = tmp.path().join("changed.iso");
    assert!(write(&p, &out2, false).is_err());
    assert!(!out2.exists(), "no partial output left");
    fs::write(src.join("big"), noise(3, 100_000)).unwrap();

    // Options: hidden names left out, size limit, following links.
    let s = Tree::from_dir(
        &src,
        &ScanOptions {
            exclude_hidden: true,
            max_file_size: Some(80_000),
            follow_symlinks: true,
            include_special: false,
        },
    )
    .unwrap();
    assert!(s.tree.get(".hidden").is_none());
    assert!(s.tree.get("big").is_none());
    assert!(
        s.warnings.iter().any(|w| w.contains("big")),
        "{:?}",
        s.warnings
    );
    assert!(matches!(s.tree.get("link"), Some(Node::File(_))));
    assert!(matches!(s.tree.get("dirlink/b.bin"), Some(Node::File(_))));
    assert!(matches!(s.tree.get("dangling"), Some(Node::Symlink(_))));
    // Followed directories count as source tree for the output check.
    let p = plan(&s.tree, &o).unwrap();
    assert!(matches!(
        write(&p, &src.join("dirlink/x.iso"), false),
        Err(MasterError::Refused(_))
    ));

    // Reproducible from disk too.
    let a = tmp.path().join("r1.iso");
    let b = tmp.path().join("r2.iso");
    let t1 = Tree::from_dir(&src, &ScanOptions::default()).unwrap().tree;
    let t2 = Tree::from_dir(&src, &ScanOptions::default()).unwrap().tree;
    write(&plan(&t1, &o).unwrap(), &a, false).unwrap();
    write(&plan(&t2, &o).unwrap(), &b, false).unwrap();
    assert!(fs::read(&a).unwrap() == fs::read(&b).unwrap());
}

#[cfg(unix)]
#[test]
fn directory_symlink_loop_is_refused_when_following() {
    let tmp = TempDir::new("loop");
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("a")).unwrap();
    std::os::unix::fs::symlink("..", src.join("a/up")).unwrap();
    // Recorded as a link by default.
    let s = Tree::from_dir(&src, &ScanOptions::default()).unwrap();
    assert!(matches!(s.tree.get("a/up"), Some(Node::Symlink(_))));
    let r = Tree::from_dir(
        &src,
        &ScanOptions {
            follow_symlinks: true,
            ..ScanOptions::default()
        },
    );
    match r {
        Err(_) => {}
        Ok(s) => assert!(
            s.warnings.iter().any(|w| w.contains("loop")),
            "{:?}",
            s.warnings
        ),
    }
}
