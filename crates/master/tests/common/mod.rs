// SPDX-License-Identifier: GPL-3.0-or-later
//! Test helpers: expected listings from a tree, and comparison against what
//! `drivesalvage-discfs` (the reader, used as the oracle) lists.
//!
//! Provenance: our own test helpers.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_discfs::{
    analyze, iso9660, udf, BadRanges, DiscImage, DiscReport, Entry, EntryKind, ExtentKind, Severity,
};
use drivesalvage_master::{
    udf_path_components, ImageReader, Meta, Node, Options, Plan, Source, SpecialKind, Time, Tree,
};

pub const T0: i64 = 1_700_000_000;

pub fn t(secs: i64) -> Time {
    Time::from_unix(secs)
}

/// Deterministic pseudo-random bytes.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A tiny deterministic generator for random trees.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// `2024-02-29T12:00:00+00:00`, how the reader formats recorded times.
pub fn when(t: Time) -> String {
    // Recorded to the second.
    let s = Time::from_unix(t.secs).to_string();
    format!("{}+00:00", s.trim_end_matches('Z'))
}

pub fn file_meta(secs: i64, mode: u32) -> Meta {
    Meta {
        mtime: t(secs),
        mode,
        uid: 1000,
        gid: 100,
    }
}

/// What one node should look like.
#[derive(Debug, Clone)]
pub struct Want {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub source: Option<Source>,
    pub mtime: String,
    /// POSIX type and permission bits.
    pub mode: u32,
    pub target: Option<String>,
}

fn walk(dir: &drivesalvage_master::Dir, prefix: &str, out: &mut Vec<Want>) {
    for (name, node) in &dir.entries {
        let path = format!("{prefix}/{name}");
        let m = node.meta();
        let (kind, size, source, ty, target) = match node {
            Node::Dir(_) => (EntryKind::Directory, 0, None, 0o040000, None),
            Node::File(f) => (
                EntryKind::File,
                f.size,
                Some(f.source.clone()),
                0o100000,
                None,
            ),
            Node::Symlink(s) => (
                EntryKind::Symlink,
                0,
                None,
                0o120000,
                Some(s.target.clone()),
            ),
            Node::Special(s) => (
                EntryKind::Other,
                0,
                None,
                match s.kind {
                    SpecialKind::Fifo => 0o010000,
                    SpecialKind::Socket => 0o140000,
                    SpecialKind::Char { .. } => 0o020000,
                    SpecialKind::Block { .. } => 0o060000,
                },
                None,
            ),
        };
        out.push(Want {
            path: path.clone(),
            kind,
            size,
            source,
            mtime: when(m.mtime),
            mode: ty | m.mode,
            target,
        });
        if let Node::Dir(d) = node {
            walk(d, &path, out);
        }
    }
}

pub fn wants(tree: &Tree) -> Vec<Want> {
    let mut v = Vec::new();
    walk(&tree.root, "", &mut v);
    v
}

pub fn open(p: &Plan) -> DiscImage<ImageReader<'_>> {
    DiscImage::new(p.reader(), 0, BadRanges::new()).unwrap()
}

/// Bytes of `len` at file offset `off` of `e`, read through its extents.
pub fn read_range<R: Read + Seek>(
    img: &mut DiscImage<R>,
    e: &Entry,
    off: u64,
    len: u64,
) -> Vec<u8> {
    let mut out = vec![0u8; len as usize];
    let end = off + len;
    for x in &e.extents {
        let (s, t) = (x.file_offset.max(off), x.file_end().min(end));
        if s >= t || x.kind == ExtentKind::Sparse {
            continue;
        }
        let d = x.disc_offset.unwrap() + (s - x.file_offset);
        img.read_raw(d, &mut out[(s - off) as usize..(t - off) as usize])
            .unwrap();
    }
    out
}

/// Expected bytes of a source.
pub fn source_range(s: &Source, off: u64, len: u64) -> Vec<u8> {
    let mut v = vec![0u8; len as usize];
    match s {
        Source::Bytes(b) => v.copy_from_slice(&b[off as usize..(off + len) as usize]),
        Source::Sparse(sp) => sp.read_at(off, &mut v),
        Source::Path(p) => {
            let mut f = std::fs::File::open(p).unwrap();
            f.seek(std::io::SeekFrom::Start(off)).unwrap();
            f.read_exact(&mut v).unwrap();
        }
    }
    v
}

/// Compare file content: whole files up to 64 MiB, else windows at the start,
/// the end, every 4 GiB - 2 KiB section boundary and every sparse data run.
pub fn check_content<R: Read + Seek>(img: &mut DiscImage<R>, e: &Entry, s: &Source, size: u64) {
    let mut windows: Vec<(u64, u64)> = Vec::new();
    if size <= 64 << 20 {
        windows.push((0, size));
    } else {
        let w = 1 << 20;
        windows.push((0, w));
        windows.push((size - w, w));
        let mut b = 0xFFFF_F800u64;
        while b < size {
            windows.push((
                b.saturating_sub(w / 2),
                w.min(size - b.saturating_sub(w / 2)),
            ));
            b += 0xFFFF_F800;
        }
        if let Source::Sparse(sp) = s {
            for (o, d) in sp.runs() {
                let st = o.saturating_sub(4096);
                let en = (o + d.len() as u64 + 4096).min(size);
                windows.push((st, en - st));
            }
        }
    }
    for (o, l) in windows {
        let got = read_range(img, e, o, l);
        let want = source_range(s, o, l);
        assert!(got == want, "{}: content differs in {o}+{l}", e.path);
    }
}

/// Which view a listing comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    RockRidge,
    Joliet,
    Udf,
}

/// Every node must be listed by `entries` (and nothing else), with kind, size,
/// content, time, mode and link target as the view records them. `patched`
/// lists files whose bytes 8..64 were replaced by a boot information table.
pub fn compare<R: Read + Seek>(
    img: &mut DiscImage<R>,
    entries: &[Entry],
    want: &[Want],
    view: View,
    patched: &[&str],
) {
    let shown = |e: &&Entry| e.path != "/rr_moved" && !e.notes.iter().any(|n| n == "hidden");
    let got: HashMap<&str, &Entry> = entries
        .iter()
        .filter(shown)
        .map(|e| (e.path.as_str(), e))
        .collect();
    assert_eq!(
        got.len(),
        entries.iter().filter(shown).count(),
        "duplicate paths in {view:?}"
    );
    let listed: Vec<&Want> = want
        .iter()
        .filter(|w| {
            view != View::Joliet || matches!(w.kind, EntryKind::File | EntryKind::Directory)
        })
        .collect();
    for w in &listed {
        let e = got
            .get(w.path.as_str())
            .unwrap_or_else(|| panic!("{view:?}: {} missing; listed: {:?}", w.path, got.keys()));
        assert_eq!(e.kind, w.kind, "{view:?} {}", w.path);
        assert_eq!(
            e.status,
            drivesalvage_discfs::Status::Intact,
            "{view:?} {}",
            w.path
        );
        assert_eq!(
            e.mtime.as_deref(),
            Some(w.mtime.as_str()),
            "{view:?} {}",
            w.path
        );
        match view {
            View::RockRidge => assert_eq!(e.mode, Some(w.mode), "{view:?} {}", w.path),
            View::Udf if w.kind != EntryKind::Other => {
                assert_eq!(e.mode, Some(w.mode & 0o170777), "{view:?} {}", w.path)
            }
            _ => {}
        }
        match w.kind {
            EntryKind::File => {
                assert_eq!(e.size, Some(w.size), "{view:?} {}", w.path);
                let s = w.source.as_ref().unwrap();
                if patched.contains(&w.path.as_str()) {
                    let mut a = read_range(img, e, 0, w.size);
                    let mut b = source_range(s, 0, w.size);
                    a[8..64].fill(0);
                    b[8..64].fill(0);
                    assert!(a == b, "{}: content differs outside the boot table", w.path);
                } else {
                    check_content(img, e, s, w.size);
                }
            }
            EntryKind::Symlink => {
                let t = w.target.as_deref().unwrap();
                match view {
                    View::RockRidge => assert!(
                        e.notes.iter().any(|n| n == &format!("symlink -> {t}")),
                        "{}: {:?}",
                        w.path,
                        e.notes
                    ),
                    View::Udf => {
                        let size = e.size.unwrap();
                        assert_eq!(
                            read_range(img, e, 0, size),
                            udf_path_components(t),
                            "{}",
                            w.path
                        );
                    }
                    View::Joliet => unreachable!(),
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        got.len(),
        listed.len(),
        "{view:?}: extra entries: {:?}",
        got.keys()
            .filter(|k| !listed.iter().any(|w| w.path == **k))
            .collect::<Vec<_>>()
    );
}

/// The reader's views of a plan.
pub struct Views {
    pub report: DiscReport,
    pub iso: Option<iso9660::IsoVolume>,
    pub udf: Option<udf::UdfVolume>,
}

pub fn views<R: Read + Seek>(img: &mut DiscImage<R>) -> Views {
    let report = analyze(img);
    let iso = iso9660::read(img);
    let nsr = report
        .recognition
        .iter()
        .find(|i| i.starts_with("NSR"))
        .cloned();
    let udf = udf::read(img, nsr.as_deref());
    Views { report, iso, udf }
}

/// The reader found no problem at all.
pub fn assert_clean(v: &Views) {
    let bad: Vec<_> = v
        .report
        .issues
        .iter()
        .filter(|i| i.severity >= Severity::Info)
        .collect();
    assert!(bad.is_empty(), "reader issues: {bad:#?}");
}

/// Check every view the options produce.
pub fn check_all(p: &Plan, tree: &Tree, o: &Options, patched: &[&str]) -> Views {
    let w = wants(tree);
    let mut img = open(p);
    let v = views(&mut img);
    assert_clean(&v);
    if o.iso9660 {
        let iso = v.iso.as_ref().expect("ISO 9660 present");
        assert_eq!(iso.info.volume_blocks, Some(p.sectors() as u32));
        assert_eq!(iso.info.rock_ridge, o.rock_ridge);
        if o.rock_ridge {
            compare(
                &mut img,
                iso.primary.as_ref().unwrap(),
                &w,
                View::RockRidge,
                patched,
            );
        }
        if o.joliet {
            assert_eq!(iso.info.joliet_level, Some(3));
            compare(
                &mut img,
                iso.joliet.as_ref().unwrap(),
                &w,
                View::Joliet,
                patched,
            );
        }
    } else {
        assert!(v.iso.is_none());
    }
    if let Some(rev) = o.udf {
        let u = v.udf.as_ref().expect("UDF present");
        assert_eq!(u.info.revision.as_deref(), Some(rev.name()));
        assert_eq!(u.info.mirror_reads, 0);
        compare(&mut img, u.tree.as_ref().unwrap(), &w, View::Udf, patched);
        // The reader matches files of a bridge by path, so the check is only
        // meaningful with full names in the ISO view (Rock Ridge, or Joliet
        // for names that fit; Joliet leaves symbolic links out).
        if o.iso9660 && (o.rock_ridge || o.joliet) {
            let c = v.report.cross_check.as_ref().expect("bridge cross-check");
            assert!(c.mismatches.is_empty(), "{c:#?}");
            if o.rock_ridge {
                assert_eq!(c.only_in_udf_count, 0, "{c:#?}");
                assert_eq!(c.only_in_iso_count, 0, "{c:#?}");
            }
        }
    } else {
        assert!(v.udf.as_ref().and_then(|u| u.tree.as_ref()).is_none());
    }
    v
}

/// A temporary directory removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "drivesalvage-master-{tag}-{}-{}",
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

/// A tree exercising most features: nested and Unicode names, empty files,
/// permissions incl. set-user-ID, symbolic links, a hard-link pair, many files.
pub fn sample_tree() -> Tree {
    let mut tr = Tree::new(Meta {
        mtime: t(T0),
        mode: 0o755,
        uid: 0,
        gid: 0,
    });
    let files: [(&str, usize, u32); 8] = [
        ("readme.txt", 1234, 0o644),
        ("empty", 0, 0o600),
        ("Docs/manual.pdf", 3 * 2048 + 5, 0o644),
        ("Docs/deeper/level/three/blob.bin", 300_000, 0o640),
        ("ümläut/ça va.txt", 77, 0o644),
        (
            "many/file-number-0042-with-a-name-long-enough-for-joliet.txt",
            10,
            0o644,
        ),
        ("exec.sh", 100, 0o755),
        ("setuid-tool", 2048, 0o4755),
    ];
    for (i, (p, n, mode)) in files.iter().enumerate() {
        tr.add_file(
            p,
            Source::bytes(noise(i as u64 + 100, *n)),
            file_meta(T0 + i as i64 * 61, *mode),
        )
        .unwrap();
    }
    for k in 0..60 {
        tr.add_file(
            &format!("many/f{k:03}"),
            Source::bytes(noise(k, 50 + k as usize)),
            file_meta(T0 - k as i64, 0o644),
        )
        .unwrap();
    }
    tr.add_dir("empty-dir", file_meta(T0 + 5, 0o700)).unwrap();
    tr.add_symlink("link-to-readme", "readme.txt", file_meta(T0 + 7, 0o777))
        .unwrap();
    tr.add_symlink("Docs/abs-link", "/usr/bin/env", file_meta(T0 + 8, 0o777))
        .unwrap();
    tr.add_symlink("Docs/up", "../readme.txt", file_meta(T0 + 9, 0o777))
        .unwrap();
    // A hard-link pair: one data extent.
    let shared = Source::bytes(noise(999, 5000));
    for p in ["hard/a", "hard/b"] {
        tr.insert(
            p,
            Node::File(drivesalvage_master::File {
                meta: file_meta(T0 + 11, 0o644),
                source: shared.clone(),
                size: 5000,
                link: Some(7),
                priority: 0,
            }),
        )
        .unwrap();
    }
    tr
}
