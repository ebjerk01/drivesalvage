// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability: multi-session images made by xorriso at test time.
//! - A real second session (`xorriso -as mkisofs -C 0,256 -M s1.iso`, its
//!   output placed at sector 256): two descriptor sets; the files the second
//!   session replaced are listed as older versions and readable.
//! - An image file grown with `xorriso -dev stdio:...` (overwriteable media:
//!   the descriptor set at 16 is rewritten): the older tree is found by
//!   scanning and its deleted files are readable under /lost+found.
//!
//! Ignored by default: `cargo test -p drivesalvage-discfs -- --ignored`.
//!
//! Provenance: our own tests; xorriso is run as a black-box oracle.

mod common;

use std::fs;
use std::process::Command;

use common::*;
use drivesalvage_discfs::session::{analyze_sessions, scan, Change};
use drivesalvage_discfs::testkit::noise;
use drivesalvage_discfs::{
    analyze_with, read_entry_data, BadRanges, DiscImage, EntryKind, Options, ScanMode,
};

fn tool(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

fn run(args: &[&str], dir: &std::path::Path) {
    let st = Command::new("xorriso")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
}

#[test]
#[ignore = "needs xorriso; run with --ignored"]
fn xorriso_second_session_replaces_files() {
    if !tool("xorriso") {
        eprintln!("xorriso not installed; skipped");
        return;
    }
    let t = TempDir::new("interop-sessions");
    let d = t.path();
    fs::create_dir_all(d.join("s1/d")).unwrap();
    fs::create_dir_all(d.join("s2/d")).unwrap();
    fs::write(d.join("s1/a.txt"), noise(1, 3000)).unwrap();
    fs::write(d.join("s1/b.bin"), noise(2, 50_000)).unwrap();
    fs::write(d.join("s1/d/x.txt"), noise(3, 10)).unwrap();
    fs::write(d.join("s2/a.txt"), noise(4, 5000)).unwrap();
    fs::write(d.join("s2/c.txt"), noise(5, 70)).unwrap();
    run(
        &["-as", "mkisofs", "-quiet", "-R", "-J", "-o", "s1.iso", "s1"],
        d,
    );
    let s1 = fs::read(d.join("s1.iso")).unwrap();
    assert!(s1.len() <= 256 * 2048);
    run(
        &[
            "-as", "mkisofs", "-quiet", "-R", "-J", "-C", "0,256", "-M", "s1.iso", "-o", "s2.iso",
            "s2",
        ],
        d,
    );
    let mut img = s1.clone();
    img.resize(256 * 2048, 0);
    img.extend(fs::read(d.join("s2.iso")).unwrap());
    let mut di = DiscImage::new(std::io::Cursor::new(img), 0, BadRanges::new()).unwrap();
    let specs = scan(&mut di, &mut |_, _| false);
    assert_eq!(
        specs.iter().map(|s| s.start).collect::<Vec<_>>(),
        [0, 256],
        "{specs:?}"
    );
    let r = analyze_sessions(&mut di, &specs, "scan");
    let last = &r.sessions[1];
    let mut paths: Vec<_> = last
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.path.as_str())
        .collect();
    paths.sort_unstable();
    // -M keeps the first session's files; a.txt is replaced, c.txt new.
    assert_eq!(paths, ["/a.txt", "/b.bin", "/c.txt", "/d/x.txt"]);
    let a = last.entries.iter().find(|e| e.path == "/a.txt").unwrap();
    assert_eq!(
        read_entry_data(&mut di, a, 1 << 20).unwrap(),
        noise(4, 5000)
    );
    assert_eq!(r.older_files.len(), 1, "{:#?}", r.older_files);
    let old = &r.older_files[0];
    assert_eq!((old.session, old.change), (1, Change::Replaced));
    assert_eq!(
        read_entry_data(&mut di, &old.entry, 1 << 20).unwrap(),
        noise(1, 3000)
    );
}

#[test]
#[ignore = "needs xorriso; run with --ignored"]
fn xorriso_grown_image_keeps_the_older_tree() {
    if !tool("xorriso") {
        eprintln!("xorriso not installed; skipped");
        return;
    }
    let t = TempDir::new("interop-grown");
    let d = t.path();
    fs::create_dir_all(d.join("s1")).unwrap();
    fs::write(d.join("s1/a.txt"), noise(1, 3000)).unwrap();
    fs::write(d.join("s1/gone.bin"), noise(2, 50_000)).unwrap();
    fs::write(d.join("new.txt"), noise(3, 100)).unwrap();
    run(&["-as", "mkisofs", "-quiet", "-R", "-o", "g.iso", "s1"], d);
    run(
        &[
            "-dev",
            "stdio:g.iso",
            "-rm",
            "/gone.bin",
            "--",
            "-map",
            "new.txt",
            "/new.txt",
            "-commit",
        ],
        d,
    );
    let img = fs::read(d.join("g.iso")).unwrap();
    let mut di = DiscImage::new(std::io::Cursor::new(img), 0, BadRanges::new()).unwrap();
    let r = analyze_with(&mut di, Options::default());
    assert!(r.entries.iter().all(|e| !e.path.contains("gone")));
    let r = analyze_with(
        &mut di,
        Options {
            scan: ScanMode::Always,
            ..Options::default()
        },
    );
    let gone = r
        .entries
        .iter()
        .find(|e| e.path.starts_with("/lost+found/") && e.path.ends_with("/gone.bin"))
        .unwrap_or_else(|| panic!("{:#?}", r.entries));
    assert!(gone.reconstructed);
    assert_eq!(
        read_entry_data(&mut di, gone, 1 << 20).unwrap(),
        noise(2, 50_000)
    );
}
