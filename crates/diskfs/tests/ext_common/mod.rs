// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers for the ext2/3/4 oracle tests: a deterministic source tree,
//! e2fsprogs (`mke2fs -d`, `debugfs`) as black boxes, and comparison of what
//! the reader lists and extracts with the source files.
//!
//! The tests skip (with a note on stderr) when e2fsprogs is not installed.
//! Oracle versions used when the tests were written: e2fsprogs 1.47.2
//! (Ubuntu), Linux 7.0 for the kernel journal fixture.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use drivesalvage_discfs::{read_entry_data, BadRanges, DiscImage, Entry, EntryKind, Status};
use drivesalvage_diskfs::{ext, FsOptions, FsReport};

/// A scratch directory removed on drop.
pub struct Tmp(pub PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn tmp(name: &str) -> Tmp {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let p = std::env::temp_dir().join(format!("ds-ext-{name}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&p).expect("scratch dir");
    Tmp(p)
}

/// The path of an e2fsprogs tool, if installed.
pub fn tool(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(["/sbin", "/usr/sbin", "/usr/local/sbin"].map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Skip the calling test when a tool is missing.
#[macro_export]
macro_rules! need {
    ($t:expr) => {
        match $crate::ext_common::tool($t) {
            Some(p) => p,
            None => {
                eprintln!("skipped: {} (e2fsprogs) is not installed", $t);
                return;
            }
        }
    };
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() >> 24) as u8).collect()
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Which kinds of content to generate.
#[derive(Clone, Copy)]
pub struct Content {
    /// Files ending in a long hole (mke2fs -d with inline_data drops such a
    /// trailing hole: a quirk of the image builder, not of the reader).
    pub trailing_hole: bool,
    /// A sparse file with data past 64 MiB (triple indirect on 1 KiB ext2).
    pub far_data: bool,
    /// Number of files in /many.
    pub many: usize,
    /// Islands of data in a sparse file (more than 336 gives a depth-2 extent
    /// tree with 1 KiB blocks).
    pub islands: usize,
}

impl Default for Content {
    fn default() -> Self {
        Content {
            trailing_hole: true,
            far_data: true,
            many: 150,
            islands: 420,
        }
    }
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Fill `dir` with the test tree.
pub fn populate(dir: &Path, c: Content) {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for i in 0..c.many {
        let n = r.below(9000) as usize;
        write(&dir.join(format!("many/file{i:03}.bin")), &r.bytes(n));
    }
    write(&dir.join("unicode/blåbærsyltetøy ✓.txt"), &r.bytes(5000));
    write(&dir.join("unicode/日本語のファイル.dat"), &r.bytes(12345));
    write(&dir.join("unicode/emoji 😀 name"), &r.bytes(77));
    let mut deep = dir.join("deep");
    for i in 0..30 {
        deep.push(format!("d{i}"));
    }
    write(&deep.join("leaf.txt"), &r.bytes(1234));
    write(&dir.join("big/large.bin"), &r.bytes(2 * 1024 * 1024 + 17));
    write(&dir.join("tiny/empty"), &[]);
    write(&dir.join("tiny/one"), &r.bytes(1));
    write(&dir.join("tiny/fifty"), &r.bytes(50));
    fs::create_dir_all(dir.join("sparse")).unwrap();
    let mut f = File::create(dir.join("sparse/islands.bin")).unwrap();
    for k in 0..c.islands as u64 {
        f.seek(SeekFrom::Start(k * 3 * 4096 + 1000)).unwrap();
        f.write_all(&r.bytes(1500)).unwrap();
    }
    if c.trailing_hole {
        f.set_len(c.islands as u64 * 3 * 4096 + 7).unwrap();
    }
    if c.trailing_hole {
        let mut f = File::create(dir.join("sparse/hole_end.bin")).unwrap();
        f.write_all(&r.bytes(5000)).unwrap();
        f.set_len(20 << 20).unwrap();
    }
    if c.far_data {
        let mut f = File::create(dir.join("sparse/far.bin")).unwrap();
        f.write_all(&r.bytes(3000)).unwrap();
        f.seek(SeekFrom::Start(70 << 20)).unwrap();
        f.write_all(&r.bytes(9000)).unwrap();
    }
    std::os::unix::fs::symlink("../tiny/one", dir.join("tiny/link_fast")).unwrap();
    std::os::unix::fs::symlink(
        format!("{}/target", "x".repeat(100)),
        dir.join("tiny/link_slow"),
    )
    .unwrap();
}

/// Regular files under `dir`, by path from the root ("/a/b").
pub fn source_files(dir: &Path) -> BTreeMap<String, PathBuf> {
    fn walk(base: &Path, d: &Path, out: &mut BTreeMap<String, PathBuf>) {
        for e in fs::read_dir(d).unwrap() {
            let e = e.unwrap();
            let t = e.file_type().unwrap();
            if t.is_dir() {
                walk(base, &e.path(), out);
            } else if t.is_file() {
                let rel = e
                    .path()
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(format!("/{rel}"), e.path());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(dir, dir, &mut m);
    m
}

/// `mke2fs -q -F <args> -d src img <size>`.
pub fn mkfs(src: &Path, img: &Path, args: &[&str], size: &str) {
    let mk = tool("mke2fs").expect("mke2fs");
    let out = Command::new(mk)
        .args(["-q", "-F"])
        .args(args)
        .arg("-d")
        .arg(src)
        .arg(img)
        .arg(size)
        .output()
        .expect("run mke2fs");
    assert!(
        out.status.success(),
        "mke2fs {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Run a debugfs request (`-w` when `write`), returning stdout.
pub fn debugfs(img: &Path, req: &str, write: bool) -> String {
    let d = tool("debugfs").expect("debugfs");
    let mut c = Command::new(d);
    if write {
        c.arg("-w");
    }
    let out = c.arg("-R").arg(req).arg(img).output().expect("run debugfs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Open and analyse.
pub fn open(img: &Path, bad: BadRanges) -> DiscImage<BufReader<File>> {
    DiscImage::new(BufReader::new(File::open(img).unwrap()), 0, bad).unwrap()
}

pub fn analyze(
    img: &Path,
    bad: BadRanges,
    deleted: bool,
) -> (FsReport, DiscImage<BufReader<File>>) {
    let mut i = open(img, bad);
    assert!(ext::probe(&mut i), "probe");
    let r = ext::analyze(&mut i, FsOptions { deleted });
    (r, i)
}

/// The bytes the reader would extract for `e`.
pub fn data(img: &mut DiscImage<BufReader<File>>, e: &Entry) -> Vec<u8> {
    read_entry_data(img, e, 1 << 30).unwrap()
}

/// Check every listed intact file against the source and every source file
/// against the listing (except those in `missing_ok`); returns the number
/// compared.
pub fn check_tree(
    rep: &FsReport,
    img: &mut DiscImage<BufReader<File>>,
    src: &Path,
    missing_ok: &[&str],
) -> usize {
    let files = source_files(src);
    let mut seen = 0;
    for e in &rep.entries {
        if e.kind != EntryKind::File {
            continue;
        }
        assert_eq!(
            e.status,
            Status::Intact,
            "{} not intact: {:?}",
            e.path,
            e.status
        );
        let want = files
            .get(&e.path)
            .unwrap_or_else(|| panic!("{} listed but not in the source", e.path));
        assert!(
            data(img, e) == fs::read(want).unwrap(),
            "{} differs",
            e.path
        );
        seen += 1;
    }
    for p in files.keys() {
        if missing_ok.iter().any(|m| p.starts_with(m)) {
            continue;
        }
        assert!(rep.entries.iter().any(|e| &e.path == p), "{p} not listed");
    }
    seen
}

/// Errors and warnings, for messages.
pub fn issues(rep: &FsReport) -> String {
    rep.issues
        .iter()
        .map(|i| format!("{:?}: {}", i.severity, i.message))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Volume block of inode `ino`'s table entry (from `debugfs imap`).
pub fn inode_block(img: &Path, ino: &str) -> u64 {
    let out = debugfs(img, &format!("imap {ino}"), false);
    let i = out.find("located at block ").expect("imap output");
    let rest = &out[i + "located at block ".len()..];
    rest.split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// First data block of a file or directory (from `debugfs blocks`).
pub fn first_block(img: &Path, path: &str) -> u64 {
    let out = debugfs(img, &format!("blocks {path}"), false);
    out.split_whitespace()
        .next()
        .expect("blocks output")
        .parse()
        .unwrap()
}
