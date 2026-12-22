// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability: images made at test time by genisoimage and xorriso (when
//! installed) must list and extract exactly the files they were made from.
//! Ignored by default: `cargo test -p drivesalvage-discfs -- --ignored`.
//! The images are temporary and never committed.
//!
//! Provenance: our own tests; genisoimage and xorriso are run as black-box
//! oracles.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::*;
use drivesalvage_discfs::testkit::noise;
use drivesalvage_discfs::{
    analyze, extract, BadRanges, DiscImage, EntryKind, ExtractOptions, Source, Status,
};

const FILES: [(&str, usize); 6] = [
    ("readme.txt", 1234),
    (
        "A Long Directory Name/Nested File With Spaces.dat",
        3 * 2048 + 5,
    ),
    ("A Long Directory Name/deeper/level/three/blob.bin", 300_000),
    ("empty", 0),
    ("ümläut/ça va.txt", 77),
    (
        "many/file-number-0042-with-a-name-long-enough-for-joliet.txt",
        10,
    ),
];

fn tool(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

fn source(dir: &Path) {
    for (i, (p, n)) in FILES.iter().enumerate() {
        let f = dir.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, noise(i as u64 + 100, *n)).unwrap();
    }
    for k in 0..60 {
        fs::write(dir.join(format!("many/f{k:03}")), noise(k, 50)).unwrap();
    }
}

fn check(iso: &Path, want: Source, expect_bridge: bool) {
    let data = fs::read(iso).unwrap();
    let mut img = DiscImage::new(std::io::Cursor::new(data), 0, BadRanges::new()).unwrap();
    let r = analyze(&mut img);
    assert_eq!(r.listing, Some(want), "{:#?}", r.issues);
    assert_eq!(r.summary.files, FILES.len() as u64 + 60);
    assert_eq!(r.summary.intact_files, r.summary.files);
    for e in &r.entries {
        assert_ne!(e.kind, EntryKind::Lost);
        assert_eq!(e.status, Status::Intact, "{e:?}");
    }
    if expect_bridge {
        let c = r.cross_check.as_ref().expect("bridge");
        assert_eq!(c.compared, r.summary.files, "{c:#?}");
        assert!(c.mismatches.is_empty(), "{c:#?}");
    }
    let t = TempDir::new("interop-out");
    let x = extract(&mut img, &r, t.path(), ExtractOptions::default()).unwrap();
    assert!(x.errors.is_empty(), "{x:#?}");
    for (i, (p, n)) in FILES.iter().enumerate() {
        assert_eq!(
            fs::read(t.path().join(p)).unwrap(),
            noise(i as u64 + 100, *n),
            "{p}"
        );
    }
}

#[test]
#[ignore = "needs genisoimage; run with --ignored"]
fn genisoimage_udf_bridge_with_joliet_and_rock_ridge() {
    if !tool("genisoimage") {
        eprintln!("genisoimage not installed; skipped");
        return;
    }
    let t = TempDir::new("interop-geniso");
    let src = t.path().join("src");
    source(&src);
    let iso = t.path().join("out.iso");
    let st = Command::new("genisoimage")
        .args([
            "-quiet",
            "-udf",
            "-J",
            "-joliet-long",
            "-R",
            "-V",
            "INTEROP",
            "-o",
        ])
        .arg(&iso)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    check(&iso, Source::Udf, true);
    // Without UDF the Rock Ridge view is used.
    let iso2 = t.path().join("out2.iso");
    let st = Command::new("genisoimage")
        .args(["-quiet", "-J", "-joliet-long", "-R", "-o"])
        .arg(&iso2)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    check(&iso2, Source::RockRidge, false);
    // Joliet only (xorriso always writes Rock Ridge, genisoimage need not).
    let iso3 = t.path().join("out3.iso");
    let st = Command::new("genisoimage")
        .args(["-quiet", "-J", "-joliet-long", "-o"])
        .arg(&iso3)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    check(&iso3, Source::Joliet, false);
}

#[test]
#[ignore = "needs xorriso; run with --ignored"]
fn xorriso_rock_ridge_and_joliet() {
    if !tool("xorriso") {
        eprintln!("xorriso not installed; skipped");
        return;
    }
    let t = TempDir::new("interop-xorriso");
    let src = t.path().join("src");
    source(&src);
    let iso = t.path().join("out.iso");
    let st = Command::new("xorriso")
        .args(["-as", "mkisofs", "-quiet", "-R", "-J", "-joliet-long", "-o"])
        .arg(&iso)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    check(&iso, Source::RockRidge, false);
}
