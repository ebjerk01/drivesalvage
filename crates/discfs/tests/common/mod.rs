// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers for the integration tests.
//!
//! Provenance: our own test helpers.
#![allow(dead_code)]

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_discfs::testkit::{noise, Built, Spec, TestFile, Udf};
use drivesalvage_discfs::{
    analyze, BadRanges, DiscImage, DiscReport, Entry, EntryKind, ExtentKind, Status, SECTOR,
};

pub type Img = DiscImage<Cursor<Vec<u8>>>;

pub fn open(b: &Built, bad: BadRanges) -> Img {
    DiscImage::new(Cursor::new(b.image.clone()), 0, bad).unwrap()
}

pub fn analyze_built(b: &Built, bad: BadRanges) -> (DiscReport, Img) {
    let mut img = open(b, bad);
    let r = analyze(&mut img);
    (r, img)
}

/// The standard set of files: nested directories, an empty file, a file whose
/// UDF entry embeds its data, and an empty directory.
pub fn sample_files() -> Vec<TestFile> {
    vec![
        TestFile::new("README.TXT", noise(1, 1000)),
        TestFile::new("docs/Manual Long Name.pdf", noise(2, 3 * 2048 + 17)),
        TestFile::new("docs/sub/deep/data.bin", noise(3, 10 * 2048)),
        TestFile::new("empty.txt", Vec::new()),
        TestFile::new("small/tiny.cfg", noise(4, 100)).embedded(),
    ]
}

pub fn spec(iso: bool, joliet: bool, rr: bool, udf: Option<Udf>) -> Spec {
    Spec {
        files: sample_files(),
        dirs: vec!["emptydir".into()],
        iso,
        joliet,
        rock_ridge: rr,
        udf,
        volume_id: "Sample Disc".into(),
    }
}

pub fn entry<'a>(r: &'a DiscReport, path: &str) -> &'a Entry {
    r.entries
        .iter()
        .find(|e| e.path == path)
        .unwrap_or_else(|| panic!("{path} not listed; have {:?}", paths(r)))
}

pub fn paths(r: &DiscReport) -> Vec<String> {
    r.entries.iter().map(|e| e.path.clone()).collect()
}

pub fn file_paths(r: &DiscReport) -> Vec<String> {
    let mut v: Vec<String> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.path.clone())
        .collect();
    v.sort();
    v
}

/// Read a file's bytes through its extents.
pub fn content(img: &mut Img, e: &Entry) -> Vec<u8> {
    let mut out = vec![0u8; e.size.unwrap() as usize];
    for x in &e.extents {
        if x.kind == ExtentKind::Sparse {
            continue;
        }
        let d = x.disc_offset.unwrap();
        let s = x.file_offset as usize;
        img.read_raw(d, &mut out[s..s + x.length as usize]).unwrap();
    }
    out
}

pub fn is_intact(e: &Entry) -> bool {
    e.status == Status::Intact
}

/// Sectors of a built file's data, in order.
pub fn data_sectors(b: &Built, path: &str) -> Vec<u64> {
    b.data[path]
        .iter()
        .flat_map(|&(s, n)| s..s + n.div_ceil(SECTOR))
        .collect()
}

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "drivesalvage-discfs-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
