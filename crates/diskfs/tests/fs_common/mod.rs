// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers for the btrfs and XFS oracle tests: a deterministic source
//! tree, the real mkfs tools as black boxes, byte searches to find where
//! structures and file data landed, and comparison of what the readers list
//! and extract with the source files.
//!
//! The tests skip (with a note on stderr) when a tool is not installed.
//! Oracle versions used when the tests were written: btrfs-progs 6.17.1,
//! xfsprogs 6.18.0, Linux 7.0.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use drivesalvage_discfs::{read_entry_data, BadRanges, DiscImage, Entry, EntryKind, Status};
use drivesalvage_diskfs::FsReport;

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
    let p = std::env::temp_dir().join(format!("ds-fs-{name}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&p).expect("scratch dir");
    Tmp(p)
}

/// The path of a tool, if installed.
pub fn tool(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(["/sbin", "/usr/sbin", "/usr/local/sbin"].map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Run a tool; panic with its stderr when it fails.
pub fn run(tool_path: &Path, args: &[&std::ffi::OsStr]) -> String {
    let out = Command::new(tool_path)
        .args(args)
        .output()
        .expect("run tool");
    assert!(
        out.status.success(),
        "{} {:?}: {}",
        tool_path.display(),
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() >> 24) as u8).collect()
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

pub fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Fill `dir` with the test tree: many small files, unicode names, a deep
/// chain, big random and compressible files, sparse files, symlinks, a hard
/// link, an empty file and folder, and `sub1/` (a subvolume for btrfs).
pub fn populate(dir: &Path, many: usize) {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for i in 0..many {
        let n = r.below(9000) as usize;
        write(&dir.join(format!("many/file{i:04}.bin")), &r.bytes(n));
    }
    write(&dir.join("unicode/blåbærsyltetøy ✓.txt"), &r.bytes(5000));
    write(&dir.join("unicode/日本語のファイル.dat"), &r.bytes(12345));
    write(&dir.join("big/random.bin"), &r.bytes(3_000_017));
    let text: Vec<u8> = (0..60000)
        .flat_map(|i| format!("line {i} of a compressible text file\n").into_bytes())
        .collect();
    write(&dir.join("big/text.txt"), &text);
    write(&dir.join("tiny/empty"), &[]);
    write(&dir.join("tiny/one"), &r.bytes(1));
    write(&dir.join("tiny/two_k"), &r.bytes(2000));
    let mut deep = dir.join("deep");
    for i in 0..20 {
        deep.push(format!("d{i}"));
    }
    write(&deep.join("leaf.txt"), b"bottom of the chain\n");
    fs::create_dir_all(dir.join("emptydir")).unwrap();
    fs::create_dir_all(dir.join("sparse")).unwrap();
    let mut f = File::create(dir.join("sparse/islands.bin")).unwrap();
    for k in 0..40u64 {
        f.seek(SeekFrom::Start(k * 5 * 4096 + 1000)).unwrap();
        f.write_all(&r.bytes(1500)).unwrap();
    }
    f.set_len(40 * 5 * 4096 + 7).unwrap();
    let mut f = File::create(dir.join("sparse/far.bin")).unwrap();
    f.write_all(&r.bytes(3000)).unwrap();
    f.seek(SeekFrom::Start(9 << 20)).unwrap();
    f.write_all(&r.bytes(9000)).unwrap();
    std::os::unix::fs::symlink("../tiny/one", dir.join("tiny/link_fast")).unwrap();
    std::os::unix::fs::symlink(
        format!("{}/target", "x".repeat(100)),
        dir.join("tiny/link_slow"),
    )
    .unwrap();
    fs::hard_link(dir.join("tiny/one"), dir.join("tiny/hardlink")).unwrap();
    write(
        &dir.join("sub1/inner/s.txt"),
        &b"in a subvolume\n".repeat(100),
    );
    write(&dir.join("sub1/data.bin"), &r.bytes(200_000));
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

pub type Img = DiscImage<BufReader<File>>;

pub fn open(img: &Path, bad: BadRanges) -> Img {
    DiscImage::new(BufReader::new(File::open(img).unwrap()), 0, bad).unwrap()
}

/// The bytes the reader would extract for `e`.
pub fn data(img: &mut Img, e: &Entry) -> Vec<u8> {
    read_entry_data(img, e, 1 << 30).unwrap()
}

/// Check every listed file against the source (intact unless in
/// `damaged_ok`) and every source file against the listing (except
/// prefixes in `missing_ok`); returns the number compared.
pub fn check_tree(rep: &FsReport, img: &mut Img, src: &Path, missing_ok: &[&str]) -> usize {
    let files = source_files(src);
    let mut seen = 0;
    for e in &rep.entries {
        if e.kind != EntryKind::File {
            continue;
        }
        assert_eq!(
            e.status,
            Status::Intact,
            "{} not intact: {:?} {:?}",
            e.path,
            e.status,
            e.notes
        );
        let want = files
            .get(&e.path)
            .unwrap_or_else(|| panic!("{} listed but not in the source", e.path));
        let got = data(img, e);
        assert!(got == fs::read(want).unwrap(), "{} differs", e.path);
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

/// Every byte offset of `needle` in the file.
pub fn find_all(img: &Path, needle: &[u8]) -> Vec<u64> {
    let b = fs::read(img).unwrap();
    let mut v = Vec::new();
    if needle.is_empty() || b.len() < needle.len() {
        return v;
    }
    let first = needle[0];
    let mut i = 0;
    while i + needle.len() <= b.len() {
        if b[i] == first && &b[i..i + needle.len()] == needle {
            v.push(i as u64);
        }
        i += 1;
    }
    v
}

/// Overwrite `len` bytes at `pos` with `fill`.
pub fn smash(img: &Path, pos: u64, len: usize, fill: u8) {
    let mut f = fs::OpenOptions::new().write(true).open(img).unwrap();
    f.seek(SeekFrom::Start(pos)).unwrap();
    f.write_all(&vec![fill; len]).unwrap();
}

/// The entry at `path`.
pub fn entry<'a>(rep: &'a FsReport, path: &str) -> &'a Entry {
    rep.entries
        .iter()
        .find(|e| e.path == path)
        .unwrap_or_else(|| panic!("{path} not listed"))
}
