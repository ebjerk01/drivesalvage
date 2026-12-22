// SPDX-License-Identifier: GPL-3.0-or-later
//! Extraction: intact files only by default, damaged ones with holes and a
//! sidecar on request, never overwriting, never escaping the output directory.
//!
//! Provenance: our own tests; generated images only.

mod common;

use std::fs;

use common::*;
use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile, Udf};
use drivesalvage_discfs::{analyze, extract, BadRanges, ExtractOptions, SECTOR};

#[test]
fn intact_files_only_by_default_then_damaged_with_sidecar() {
    let b = build(&spec(true, true, false, Some(Udf::V250Metadata)));
    let secs = data_sectors(&b, "/docs/sub/deep/data.bin");
    let bad = BadRanges::from_sectors([(secs[2], 2)]);
    let (r, mut img) = analyze_built(&b, bad);
    let t = TempDir::new("extract");
    let out = t.path().join("out");
    let x = extract(&mut img, &r, &out, ExtractOptions::default()).unwrap();
    assert_eq!(x.written.len(), 4, "{x:#?}");
    assert!(x.errors.is_empty());
    assert_eq!(x.skipped.len(), 1);
    assert!(x.skipped[0].reason.contains("--include-damaged"));
    for f in sample_files() {
        let p = out.join(&f.path);
        if f.path.ends_with("data.bin") {
            assert!(!p.exists());
        } else {
            assert_eq!(fs::read(&p).unwrap(), f.data, "{}", f.path);
        }
    }
    assert!(out.join("emptydir").is_dir());

    let out2 = t.path().join("out2");
    let opts = ExtractOptions {
        include_damaged: true,
        force: false,
    };
    let x = extract(&mut img, &r, &out2, opts).unwrap();
    assert_eq!(x.written.len(), 5);
    let w = x.written.iter().find(|w| w.damaged).unwrap();
    assert_eq!(w.hole_bytes, 2 * SECTOR);
    let mut want = noise(3, 10 * 2048);
    want[2 * 2048..4 * 2048].fill(0);
    let p = out2.join("docs/sub/deep/data.bin");
    assert_eq!(fs::read(&p).unwrap(), want);
    let side: serde_json::Value =
        serde_json::from_slice(&fs::read(out2.join("docs/sub/deep/data.bin.damage.json")).unwrap())
            .unwrap();
    assert_eq!(side["hole_bytes"], 4096);
    assert_eq!(side["holes"][0]["start"], 4096);
    assert_eq!(side["holes"][0]["end"], 8192);
    assert_eq!(side["path"], "/docs/sub/deep/data.bin");
}

#[test]
fn never_overwrites_without_force() {
    let b = build(&spec(false, false, false, Some(Udf::V102)));
    let (r, mut img) = analyze_built(&b, BadRanges::new());
    let t = TempDir::new("overwrite");
    let out = t.path();
    fs::write(out.join("README.TXT"), b"keep me").unwrap();
    let x = extract(&mut img, &r, out, ExtractOptions::default()).unwrap();
    assert_eq!(x.errors.len(), 1);
    assert!(x.errors[0].reason.contains("already exists"));
    assert_eq!(fs::read(out.join("README.TXT")).unwrap(), b"keep me");
    // Everything already there now; a second run fails for every file.
    let x = extract(&mut img, &r, out, ExtractOptions::default()).unwrap();
    assert_eq!(x.errors.len(), 5);
    // --force replaces regular files, but not a directory in the way.
    fs::remove_file(out.join("empty.txt")).unwrap();
    fs::create_dir(out.join("empty.txt")).unwrap();
    let force = ExtractOptions {
        include_damaged: false,
        force: true,
    };
    let x = extract(&mut img, &r, out, force).unwrap();
    assert_eq!(x.errors.len(), 1, "{x:#?}");
    assert!(x.errors[0].reason.contains("not a regular file"));
    assert_eq!(fs::read(out.join("README.TXT")).unwrap(), noise(1, 1000));
}

#[test]
fn hostile_names_stay_inside_the_output() {
    let s = Spec {
        files: vec![
            TestFile::new("a/../../escape.txt", noise(1, 10)),
            TestFile::new("same", noise(2, 10)),
        ],
        iso: false,
        udf: Some(Udf::V102),
        ..Spec::default()
    };
    let b = build(&s);
    let mut img = open(&b, BadRanges::new());
    let r = analyze(&mut img);
    assert!(file_paths(&r).contains(&"/a/../../escape.txt".to_string()));
    let t = TempDir::new("hostile");
    let out = t.path().join("out");
    let x = extract(&mut img, &r, &out, ExtractOptions::default()).unwrap();
    assert!(x.errors.is_empty(), "{x:#?}");
    assert!(out.join("a/_../_../escape.txt").is_file());
    assert!(!t.path().join("escape.txt").exists());
}
