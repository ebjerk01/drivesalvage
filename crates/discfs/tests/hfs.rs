// SPDX-License-Identifier: GPL-3.0-or-later
//! HFS and HFS+: listing, extents, extraction (AppleDouble resource forks
//! included), Apple partition maps, hybrid discs, the HFS wrapper, damage
//! (unreadable catalog nodes, headers, extents overflow nodes), catalog
//! reconstruction by scanning, hostile inputs, and volumes made by hfsutils,
//! hfsprogs and xorriso when they are installed.
//!
//! Provenance: our own tests; hfsutils, hfsprogs, genisoimage and xorriso are
//! run as black-box oracles when installed.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use common::TempDir;
use drivesalvage_discfs::hfs::appledouble;
use drivesalvage_discfs::hfs::testkit::{
    build, Container, HfsBuilt, HfsFile, HfsSpec, MTIME_HFS, MTIME_PLUS,
};
use drivesalvage_discfs::testkit::noise;
use drivesalvage_discfs::{
    analyze, analyze_with, extract, hfs, read_entry_data, BadRanges, ByteRange, DiscImage,
    DiscReport, Entry, EntryKind, ExtractOptions, Options, Severity, Source, Status, View, SECTOR,
};

type Img = DiscImage<Cursor<Vec<u8>>>;

fn open(image: &[u8], bad: BadRanges) -> Img {
    DiscImage::new(Cursor::new(image.to_vec()), 0, bad).unwrap()
}

fn hfs_view(image: &[u8], bad: BadRanges) -> (DiscReport, Img) {
    let mut img = open(image, bad);
    let r = analyze_with(
        &mut img,
        Options {
            view: View::Hfs,
            ..Options::default()
        },
    );
    (r, img)
}

fn entry<'a>(r: &'a DiscReport, path: &str) -> &'a Entry {
    r.entries
        .iter()
        .find(|e| e.path == path)
        .unwrap_or_else(|| {
            panic!(
                "{path:?} not listed; have {:#?}",
                r.entries.iter().map(|e| &e.path).collect::<Vec<_>>()
            )
        })
}

fn finfo(f: &HfsFile) -> [u8; 32] {
    let mut fi = [0u8; 32];
    fi[..4].copy_from_slice(&f.ftype);
    fi[4..8].copy_from_slice(&f.creator);
    fi
}

fn apple_double(f: &HfsFile) -> Vec<u8> {
    let mut v = appledouble::header(&finfo(f), f.rsrc.len() as u64);
    v.extend_from_slice(&f.rsrc);
    v
}

/// Every regular file the reader should list, with its bytes.
fn expected(spec: &HfsSpec) -> BTreeMap<String, Vec<u8>> {
    let mut m = BTreeMap::new();
    for f in &spec.files {
        m.insert(format!("/{}", f.path), f.data.clone());
        if !f.rsrc.is_empty() {
            let (dir, name) = f.path.rsplit_once('/').unwrap_or(("", &f.path));
            let p = if dir.is_empty() {
                format!("/._{name}")
            } else {
                format!("/{dir}/._{name}")
            };
            m.insert(p, apple_double(f));
        }
    }
    for (paths, data) in &spec.hard_links {
        for p in paths {
            m.insert(format!("/{p}"), data.clone());
        }
    }
    m
}

fn files_of(r: &DiscReport) -> Vec<String> {
    r.entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.path.clone())
        .collect()
}

/// Listing, bytes through the extents and extraction all match the spec.
fn check_all(spec: &HfsSpec, b: &HfsBuilt, want: Source) -> (DiscReport, Img) {
    let (r, mut img) = hfs_view(&b.image, BadRanges::new());
    assert_eq!(r.listing, Some(want), "{:#?}", r.issues);
    let exp = expected(spec);
    assert_eq!(
        files_of(&r),
        exp.keys().cloned().collect::<Vec<_>>(),
        "{:#?}",
        r.issues
    );
    for (p, data) in &exp {
        let e = entry(&r, p);
        assert_eq!(e.status, Status::Intact, "{p}: {e:?}");
        assert_eq!(e.source, want);
        assert_eq!(e.size, Some(data.len() as u64), "{p}");
        assert!(!e.reconstructed, "{p}");
        let got = read_entry_data(&mut img, e, 1 << 26).unwrap();
        assert!(got == *data, "{p}: content differs");
        assert_eq!(
            e.mtime.as_deref(),
            Some(if spec.plus { MTIME_PLUS } else { MTIME_HFS })
        );
    }
    for d in &spec.dirs {
        assert_eq!(entry(&r, &format!("/{d}")).kind, EntryKind::Directory);
    }
    assert!(
        r.issues.iter().all(|i| i.severity < Severity::Warning),
        "{:#?}",
        r.issues
    );
    let t = TempDir::new("hfs-extract");
    let x = extract(&mut img, &r, t.path(), ExtractOptions::default()).unwrap();
    assert!(x.errors.is_empty(), "{x:#?}");
    for (p, data) in &exp {
        let on_disk = fs::read(t.path().join(&p[1..])).unwrap();
        assert!(on_disk == *data, "extracted {p} differs");
    }
    (r, img)
}

fn rich_plus() -> HfsSpec {
    let mut s = HfsSpec::plus(vec![
        HfsFile::new("ReadMe.txt", noise(1, 1000))
            .typed(b"TEXT", b"ttxt")
            .rsrc(noise(2, 3000)),
        HfsFile::new("Docs/Deep/Nested/data.bin", noise(3, 10 * 2048)),
        HfsFile::new("Docs/frag.bin", noise(4, 20 * 2048 - 7)).fragmented(20),
        HfsFile::new("Docs/frag rsrc", noise(5, 100)).rsrc(noise(6, 5000)),
        HfsFile::new("a:b slash.txt", noise(7, 77)),
        HfsFile::new("Ünïcødé/日本語 ファイル.txt", noise(8, 4097)),
        HfsFile::new("empty", Vec::new()),
    ]);
    s.dirs = vec!["Empty Folder".into()];
    s.symlinks = vec![("Docs/link".into(), "frag.bin".into())];
    s.hard_links = vec![(
        vec!["hl one.txt".into(), "Docs/hl two.txt".into()],
        noise(9, 3333),
    )];
    s.journaled = true;
    s
}

fn rich_hfs() -> HfsSpec {
    let mut s = HfsSpec::hfs(vec![
        HfsFile::new("Read Me", noise(11, 1500))
            .typed(b"TEXT", b"MSWD")
            .rsrc(noise(12, 700)),
        HfsFile::new("Café/Résumé ça.txt", noise(13, 5 * 2048)),
        HfsFile::new("Café/Frag", noise(14, 7 * 2048 + 1)).fragmented(8),
        HfsFile::new("a:b", noise(15, 10)),
        HfsFile::new("Folder/Sub/deep", noise(16, 2048)),
    ]);
    s.dirs = vec!["Empty".into()];
    s
}

#[test]
fn hfs_plus_listing_extents_and_extraction() {
    let spec = rich_plus();
    let b = build(&spec);
    let (r, _) = check_all(&spec, &b, Source::HfsPlus);
    let info = r.hfs.as_ref().unwrap();
    assert_eq!(info.kind, "hfs_plus");
    assert_eq!(info.header, "primary");
    assert_eq!(info.block_size, 2048);
    assert_eq!(info.catalog_node_size, Some(4096));
    assert_eq!(info.volume_name.as_deref(), Some("Test Volume"));
    assert!(info.journaled);
    assert!(!info.hybrid);
    assert_eq!(
        info.hidden,
        vec![
            "\\0\\0\\0\\0HFS+ Private Data",
            ".journal",
            ".journal_info_block"
        ]
    );
    // The fragmented file needs two extents overflow records (8 + 8 + 4).
    let frag = entry(&r, "/Docs/frag.bin");
    assert_eq!(frag.extents.len(), 20);
    let want: Vec<(u64, u64)> = b.data["/Docs/frag.bin"].clone();
    let got: Vec<(u64, u64)> = frag
        .extents
        .iter()
        .map(|x| (x.disc_offset.unwrap(), x.length))
        .collect();
    assert_eq!(got, want);
    // '/' in a name shows as ':'; the symlink and its target.
    entry(&r, "/a:b slash.txt");
    let l = entry(&r, "/Docs/link");
    assert_eq!(l.kind, EntryKind::Symlink);
    assert!(l.notes.iter().any(|n| n == "symlink -> frag.bin"), "{l:?}");
    assert_eq!(l.mode, Some(0o120755));
    assert!(entry(&r, "/hl one.txt")
        .notes
        .iter()
        .any(|n| n.starts_with("hard link")));
    assert_eq!(entry(&r, "/ReadMe.txt").mode, Some(0o100644));
    assert!(entry(&r, "/ReadMe.txt")
        .notes
        .iter()
        .any(|n| n == "Mac type 'TEXT', creator 'ttxt'"));
    assert!(!r.entries.iter().any(|e| e.path.contains("Private")));
    assert_eq!(
        entry(&r, "/Docs").mtime.as_deref(),
        Some(MTIME_PLUS),
        "directories carry their dates"
    );
    // The AppleDouble file starts with the synthetic header.
    let ad = entry(&r, "/._ReadMe.txt");
    assert_eq!(
        ad.extents[0].kind,
        drivesalvage_discfs::ExtentKind::Synthetic
    );
    assert_eq!(ad.extents[0].length, appledouble::HEADER_LEN);
    assert_eq!(ad.extents[1].disc_offset, Some(b.rsrc["/ReadMe.txt"][0].0));
}

#[test]
fn hfsx_and_small_nodes() {
    let mut spec = rich_plus();
    spec.hfsx = true;
    spec.node_size = 512;
    spec.block_size = 4096;
    let b = build(&spec);
    assert!(!b.catalog_index.is_empty(), "want a multi-level catalog");
    assert!(b.catalog_leaves.len() > 4);
    let (r, _) = check_all(&spec, &b, Source::HfsPlus);
    let info = r.hfs.as_ref().unwrap();
    assert_eq!(info.kind, "hfsx");
    assert!(info.case_sensitive);
    assert_eq!(info.catalog_node_size, Some(512));
}

#[test]
fn hfs_listing_extents_and_extraction() {
    let spec = rich_hfs();
    let b = build(&spec);
    let (r, _) = check_all(&spec, &b, Source::Hfs);
    let info = r.hfs.as_ref().unwrap();
    assert_eq!(info.kind, "hfs");
    assert_eq!(info.volume_name.as_deref(), Some("Test Volume"));
    assert_eq!(info.catalog_node_size, Some(512));
    assert_eq!(info.block_size, 2048);
    // 8 pieces: 3 in the catalog record, 3 + 2 in overflow records.
    assert_eq!(entry(&r, "/Café/Frag").extents.len(), 8);
    entry(&r, "/a:b");
    assert!(entry(&r, "/Read Me").mode.is_none());
}

#[test]
fn apple_partition_maps_and_wrapper() {
    for c in [
        Container::Apm { unit: 512 },
        Container::Apm { unit: 2048 },
        Container::Wrapper,
    ] {
        let mut spec = rich_plus();
        spec.container = c;
        let b = build(&spec);
        let (r, _) = check_all(&spec, &b, Source::HfsPlus);
        let info = r.hfs.as_ref().unwrap();
        assert_eq!(info.partition_offset, b.partition_offset, "{c:?}");
        assert_eq!(info.volume_offset, b.volume_offset, "{c:?}");
        if let Container::Apm { unit } = c {
            assert_eq!(info.apm_block_size, Some(unit));
            assert_eq!(info.partitions.len(), 2);
            assert_eq!(info.partitions[1].part_type, "Apple_HFS");
            assert_eq!(info.partitions[1].offset, b.partition_offset);
        } else {
            assert_eq!(info.kind, "hfs_wrapper_plus");
        }
    }
    let mut spec = rich_hfs();
    spec.container = Container::Apm { unit: 512 };
    let b = build(&spec);
    check_all(&spec, &b, Source::Hfs);
}

#[test]
fn hybrid_iso_hfs_disc() {
    let mut spec = rich_plus();
    spec.container = Container::Hybrid;
    let b = build(&spec);
    check_all(&spec, &b, Source::HfsPlus);
    // The default view is ISO 9660; the HFS side is announced.
    let mut img = open(&b.image, BadRanges::new());
    let r = analyze(&mut img);
    assert_eq!(r.listing, Some(Source::RockRidge));
    let info = r.hfs.as_ref().unwrap();
    assert!(info.hybrid);
    assert!(
        r.issues
            .iter()
            .any(|i| i.area == "hfs" && i.message.contains("hybrid disc")),
        "{:#?}",
        r.issues
    );
}

#[test]
fn ordinary_images_are_not_hfs() {
    let iso = drivesalvage_discfs::testkit::build(&drivesalvage_discfs::testkit::Spec::default());
    let mut img = open(&iso.image, BadRanges::new());
    assert!(hfs::read(&mut img).is_none());
    for len in [0usize, 100, 2048, 64 * 1024] {
        let mut img = open(&vec![0u8; len], BadRanges::new());
        assert!(hfs::read(&mut img).is_none());
    }
}

#[test]
fn damaged_data_maps_to_file_and_appledouble_offsets() {
    let spec = rich_plus();
    let b = build(&spec);
    let (d, _) = b.data["/Docs/Deep/Nested/data.bin"][0];
    let (rs, _) = b.rsrc["/ReadMe.txt"][0];
    let bad = BadRanges::from_sectors([(d / SECTOR + 2, 1), (rs / SECTOR, 1)]);
    let (r, _) = hfs_view(&b.image, bad);
    let e = entry(&r, "/Docs/Deep/Nested/data.bin");
    match &e.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => assert_eq!(bad_byte_ranges, &[ByteRange::new(2 * 2048, 3 * 2048)]),
        s => panic!("{s:?}"),
    }
    let ad = entry(&r, "/._ReadMe.txt");
    let hl = appledouble::HEADER_LEN;
    match &ad.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => assert_eq!(bad_byte_ranges, &[ByteRange::new(hl, hl + 2048)]),
        s => panic!("{s:?}"),
    }
    assert_eq!(entry(&r, "/ReadMe.txt").status, Status::Intact);
}

#[test]
fn unreadable_catalog_leaf_becomes_a_lost_area() {
    let mut spec = rich_plus();
    spec.node_size = 512;
    let b = build(&spec);
    let n = b.record_node["/Docs/Deep/Nested/data.bin"];
    let (d, l) = b.catalog_nodes[n as usize];
    let s = d / SECTOR;
    let (r, _) = hfs_view(&b.image, BadRanges::from_ranges([ByteRange::new(d, d + l)]));
    let lost: Vec<&Entry> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Lost)
        .collect();
    assert!(!lost.is_empty());
    assert!(
        lost.iter()
            .any(|e| e.path.starts_with("/Docs/Deep/Nested/<catalog node")),
        "{lost:#?}"
    );
    assert!(r
        .issues
        .iter()
        .any(|i| i.severity == Severity::Error && i.area == "hfs" && i.sector == Some(s)));
    // Files in other nodes are still there.
    assert_eq!(entry(&r, "/ReadMe.txt").status, Status::Intact);
}

#[test]
fn unreadable_index_node_is_bridged_by_the_leaf_chain() {
    let mut spec = rich_plus();
    spec.node_size = 512;
    let b = build(&spec);
    let root = *b.catalog_index.last().unwrap();
    let (d, l) = b.catalog_nodes[root as usize];
    let (r, _) = hfs_view(&b.image, BadRanges::from_ranges([ByteRange::new(d, d + l)]));
    assert!(r.entries.iter().all(|e| e.kind != EntryKind::Lost));
    assert_eq!(
        files_of(&r),
        expected(&spec).keys().cloned().collect::<Vec<_>>()
    );
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("reached through the leaf chain")));
    assert!(r.entries.iter().all(|e| !e.reconstructed));
}

#[test]
fn unreadable_extents_overflow_makes_fragmented_files_unknown() {
    let spec = rich_plus();
    let b = build(&spec);
    let bad = BadRanges::from_ranges(
        b.extents_nodes[1..]
            .iter()
            .map(|&(d, l)| ByteRange::new(d, d + l)),
    );
    let (r, _) = hfs_view(&b.image, bad);
    let f = entry(&r, "/Docs/frag.bin");
    assert!(f.is_unknown(), "{f:?}");
    assert_eq!(f.extents.len(), 8, "the first 8 extents are still known");
    assert_eq!(entry(&r, "/ReadMe.txt").status, Status::Intact);
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("extents overflow")));
}

#[test]
fn unreadable_volume_header_uses_the_alternate() {
    for c in [Container::Bare, Container::Apm { unit: 2048 }] {
        for plus in [true, false] {
            let mut spec = if plus { rich_plus() } else { rich_hfs() };
            spec.container = c;
            let b = build(&spec);
            let bad =
                BadRanges::from_ranges([ByteRange::new(b.primary_header, b.primary_header + 512)]);
            let (r, mut img) = hfs_view(&b.image, bad);
            let info = r.hfs.as_ref().unwrap();
            assert_eq!(info.header, "alternate", "{c:?} {plus}: {:#?}", r.issues);
            assert_eq!(info.header_offset, Some(b.alternate_header));
            assert!(r
                .issues
                .iter()
                .any(|i| i.severity == Severity::Error && i.message.contains("alternate")));
            for (p, data) in expected(&spec) {
                let e = entry(&r, &p);
                assert_eq!(read_entry_data(&mut img, e, 1 << 26).unwrap(), data);
            }
        }
    }
}

#[test]
fn unreadable_catalog_header_node_rebuilds_by_scanning() {
    for plus in [true, false] {
        let spec = if plus { rich_plus() } else { rich_hfs() };
        let b = build(&spec);
        let (s, c) = b.catalog_sectors(0);
        // HFS nodes are 512 bytes: damage only that node's bytes.
        let (d, l) = b.catalog_nodes[0];
        let bad = if plus {
            BadRanges::from_sectors([(s, c)])
        } else {
            BadRanges::from_ranges([ByteRange::new(d, d + l)])
        };
        let (r, mut img) = hfs_view(&b.image, bad);
        let info = r.hfs.as_ref().unwrap();
        assert!(info.reconstructed);
        assert!(r
            .issues
            .iter()
            .any(|i| i.message.starts_with("catalog rebuilt from")));
        for (p, data) in expected(&spec) {
            let e = entry(&r, &p);
            assert!(e.reconstructed, "{p}");
            assert_eq!(read_entry_data(&mut img, e, 1 << 26).unwrap(), data, "{p}");
        }
    }
}

#[test]
fn lost_parent_folders_go_to_lost_and_found() {
    let mut spec = rich_plus();
    spec.node_size = 512;
    let b = build(&spec);
    // Lose the header node (forcing a scan) and every node holding the folder
    // record or the thread of /Docs/Deep.
    let mut ranges = vec![b.catalog_nodes[0]];
    for n in [b.record_node["/Docs/Deep"], b.thread_node["/Docs/Deep"]] {
        ranges.push(b.catalog_nodes[n as usize]);
    }
    let cnid = b.cnids["/Docs/Deep"];
    let bad = BadRanges::from_ranges(ranges.iter().map(|&(d, l)| ByteRange::new(d, d + l)));
    let (r, mut img) = hfs_view(&b.image, bad);
    let p = format!("/lost+found/#{cnid}/Nested/data.bin");
    // The file record itself may sit in a lost node too.
    if let Some(e) = r.entries.iter().find(|e| e.path == p) {
        assert!(e.reconstructed);
        assert_eq!(
            read_entry_data(&mut img, e, 1 << 26).unwrap(),
            noise(3, 10 * 2048)
        );
        let d = entry(&r, &format!("/lost+found/#{cnid}"));
        assert_eq!(d.kind, EntryKind::Directory);
        assert!(d.reconstructed);
    } else {
        assert!(
            r.entries.iter().any(|e| e.path.starts_with("/lost+found")),
            "{:#?}",
            r.entries.iter().map(|e| &e.path).collect::<Vec<_>>()
        );
    }
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("placed under /lost+found")));
    // The unreadable catalog area is listed as lost.
    assert!(r.entries.iter().any(|e| e.kind == EntryKind::Lost));
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("of the catalog file are unreadable")));
}

#[test]
fn both_headers_unreadable_scans_the_partition() {
    let mut spec = rich_plus();
    spec.container = Container::Apm { unit: 512 };
    let b = build(&spec);
    let bad = BadRanges::from_ranges([
        ByteRange::new(b.primary_header, b.primary_header + 512),
        ByteRange::new(b.alternate_header, b.alternate_header + 512),
    ]);
    let (r, mut img) = hfs_view(&b.image, bad);
    let info = r.hfs.as_ref().unwrap();
    assert_eq!(info.header, "none");
    assert!(info.reconstructed);
    assert_eq!(
        files_of(&r),
        expected(&spec).keys().cloned().collect::<Vec<_>>(),
        "{:#?}",
        r.issues
    );
    for e in r.entries.iter().filter(|e| e.kind == EntryKind::File) {
        assert!(e.reconstructed);
        // The block size is only a guess: never claimed intact.
        assert!(e.is_unknown(), "{e:?}");
        if info.block_size == 2048 && e.size.unwrap_or(0) > 0 && !e.path.contains("frag") {
            let want = &expected(&spec)[&e.path];
            assert_eq!(&read_entry_data(&mut img, e, 1 << 26).unwrap(), want);
        }
    }
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("guessed allocation block size")));
}

// ---------------------------------------------------------------- hostile

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn survive(image: Vec<u8>, bad: BadRanges) {
    let mut img = open(&image, bad);
    let _ = hfs::read(&mut img);
    let r = analyze_with(
        &mut img,
        Options {
            view: View::Hfs,
            ..Options::default()
        },
    );
    let s = &r.summary;
    assert_eq!(s.files, s.intact_files + s.damaged_files + s.unknown_files);
    serde_json::to_string(&r).unwrap();
}

#[test]
fn mutated_hfs_images_do_not_panic() {
    let mut small = rich_plus();
    small.node_size = 512;
    let mut apm = rich_hfs();
    apm.container = Container::Apm { unit: 512 };
    let bases: Vec<HfsBuilt> = [rich_plus(), small, rich_hfs(), apm]
        .iter()
        .map(build)
        .collect();
    let mut rng = Rng(0x4846_5321_0000_0001);
    for (k, b) in bases.iter().enumerate() {
        // Metadata: the headers, the B-tree files and the partition map.
        let mut hot: Vec<(u64, u64)> = b.catalog_nodes.clone();
        hot.extend(&b.extents_nodes);
        hot.push((b.primary_header, 512));
        hot.push((b.alternate_header, 512));
        hot.push((0, 4096));
        for round in 0..120 {
            let mut img = b.image.clone();
            let mut bad = Vec::new();
            match round % 5 {
                0 => {
                    for _ in 0..1 + rng.below(60) {
                        let (d, l) = hot[rng.below(hot.len() as u64) as usize];
                        let i = (d + rng.below(l)) as usize;
                        img[i] ^= 1 << rng.below(8);
                    }
                }
                1 => {
                    for _ in 0..1 + rng.below(4) {
                        let (d, l) = hot[rng.below(hot.len() as u64) as usize];
                        let z = noise(rng.next(), l as usize);
                        img[d as usize..(d + l) as usize].copy_from_slice(&z);
                    }
                }
                2 => {
                    // Garbage at the signature positions.
                    for p in [0usize, 512, 1024, b.primary_header as usize] {
                        let z = noise(rng.next(), 512);
                        if rng.below(2) == 0 {
                            img[p..p + 2].copy_from_slice(&z[..2]);
                        } else {
                            img[p + 2..p + 512].copy_from_slice(&z[2..]);
                        }
                    }
                }
                3 => {
                    for _ in 0..1 + rng.below(4) {
                        let (d, l) = hot[rng.below(hot.len() as u64) as usize];
                        let a = d + rng.below(l);
                        bad.push(ByteRange::new(a, a + 1 + rng.below(4096)));
                    }
                }
                _ => {
                    // Record offsets and counts set to extremes.
                    let (d, l) = hot[rng.below(hot.len() as u64) as usize];
                    let d = d as usize;
                    let l = l as usize;
                    for v in [0u8, 0xFF] {
                        if rng.below(2) == 0 {
                            img[d + 10] = v;
                            img[d + 11] = v;
                        }
                        if l >= 2 && rng.below(2) == 0 {
                            img[d + l - 1] = v;
                            img[d + l - 2] = v;
                        }
                    }
                }
            }
            let r = std::panic::catch_unwind(|| survive(img, BadRanges::from_ranges(bad)));
            assert!(r.is_ok(), "base {k} round {round} panicked");
        }
        // Truncated at many points.
        let n = b.image.len();
        for cut in (0..n).step_by(n / 29 + 1) {
            survive(b.image[..cut].to_vec(), BadRanges::new());
        }
    }
    // Every byte bad, and pure noise with an HFS+ signature.
    survive(
        bases[0].image.clone(),
        BadRanges::from_ranges([ByteRange::new(0, u64::MAX)]),
    );
    for seed in 0..20 {
        let mut z = noise(seed, 256 * 1024);
        z[1024..1026].copy_from_slice(b"H+");
        z[1026..1028].copy_from_slice(&[0, 4]);
        z[1064..1068].copy_from_slice(&[0, 0, 8, 0]);
        survive(z.clone(), BadRanges::new());
        z[1024..1026].copy_from_slice(b"BD");
        survive(z.clone(), BadRanges::new());
        z[0..2].copy_from_slice(b"ER");
        z[512..514].copy_from_slice(b"PM");
        survive(z, BadRanges::new());
    }
}

#[test]
fn extraction_of_garbage_does_not_panic() {
    let mut rng = Rng(99);
    let b = build(&rich_plus());
    for _ in 0..10 {
        let mut image = b.image.clone();
        for _ in 0..30 {
            let (d, l) = b.catalog_nodes[rng.below(b.catalog_nodes.len() as u64) as usize];
            image[(d + rng.below(l)) as usize] = rng.next() as u8;
        }
        let (r, mut img) = hfs_view(&image, BadRanges::new());
        let t = TempDir::new("hfs-fuzz-extract");
        let opts = ExtractOptions {
            include_damaged: true,
            force: false,
        };
        let _ = extract(&mut img, &r, t.path(), opts).unwrap();
    }
}

// ---------------------------------------------------------------- oracles

fn tool(name: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run(cmd: &mut Command) {
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{cmd:?}: {}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Files of a source tree: relative path -> bytes.
fn tree_of(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, d: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
                out.insert(format!("/{rel}"), fs::read(&p).unwrap());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(dir, dir, &mut m);
    m
}

fn check_against(r: &DiscReport, img: &mut Img, want: &BTreeMap<String, Vec<u8>>) {
    check_except(r, img, want, &[]);
}

/// Like [`check_against`], ignoring the listed extra files (the Finder's
/// desktop database that HFS mastering tools add).
fn check_except(r: &DiscReport, img: &mut Img, want: &BTreeMap<String, Vec<u8>>, extra: &[&str]) {
    let info = r.hfs.as_ref().unwrap();
    assert!(!info.reconstructed, "{info:#?} {:#?}", r.issues);
    assert!(
        r.issues.iter().all(|i| i.severity < Severity::Warning),
        "{:#?}",
        r.issues
    );
    assert_eq!(
        files_of(r)
            .into_iter()
            .filter(|p| !extra.contains(&p.as_str()))
            .collect::<Vec<_>>(),
        want.keys().cloned().collect::<Vec<_>>(),
        "{:#?}",
        r.issues
    );
    for (p, data) in want {
        let e = entry(r, p);
        assert_eq!(e.status, Status::Intact, "{p}");
        assert!(read_entry_data(img, e, 1 << 28).unwrap() == *data, "{p}");
    }
}

fn source(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let files: [(&str, usize); 6] = [
        ("readme.txt", 1234),
        ("Folder/Nested File.dat", 3 * 2048 + 5),
        ("Folder/deeper/level/blob.bin", 300_000),
        ("empty", 0),
        ("many/f-0042.txt", 10),
        ("Folder/second.bin", 70_000),
    ];
    for (i, (p, n)) in files.iter().enumerate() {
        let f = dir.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, noise(i as u64 + 500, *n)).unwrap();
    }
    for k in 0..40 {
        fs::write(dir.join(format!("many/f{k:03}")), noise(k, 50 + k as usize)).unwrap();
    }
    tree_of(dir)
}

#[test]
fn oracle_xorriso_hfsplus_hybrid() {
    if !tool("xorriso") {
        eprintln!("xorriso not installed; skipped");
        return;
    }
    let t = TempDir::new("hfs-xorriso");
    let src = t.path().join("src");
    let want = source(&src);
    let iso = t.path().join("h.iso");
    run(Command::new("xorriso")
        .args([
            "-as", "mkisofs", "-quiet", "-R", "-J", "-hfsplus", "-V", "ORACLE", "-o",
        ])
        .arg(&iso)
        .arg(&src));
    let data = fs::read(&iso).unwrap();
    let (r, mut img) = hfs_view(&data, BadRanges::new());
    assert_eq!(r.listing, Some(Source::HfsPlus), "{:#?}", r.issues);
    let info = r.hfs.as_ref().unwrap();
    assert!(info.hybrid);
    assert!(!info.partitions.is_empty());
    check_against(&r, &mut img, &want);
    let out = t.path().join("out");
    let x = extract(&mut img, &r, &out, ExtractOptions::default()).unwrap();
    assert!(x.errors.is_empty(), "{x:#?}");
    assert_eq!(tree_of(&out), want);
}

#[test]
fn oracle_genisoimage_hfs_hybrid() {
    if !tool("genisoimage") {
        eprintln!("genisoimage not installed; skipped");
        return;
    }
    let t = TempDir::new("hfs-geniso");
    let src = t.path().join("src");
    let want = source(&src);
    let iso = t.path().join("g.iso");
    run(Command::new("genisoimage")
        .args(["-quiet", "-r", "-hfs", "-V", "ORACLE", "-o"])
        .arg(&iso)
        .arg(&src));
    let data = fs::read(&iso).unwrap();
    let (r, mut img) = hfs_view(&data, BadRanges::new());
    assert_eq!(r.listing, Some(Source::Hfs), "{:#?}", r.issues);
    let info = r.hfs.as_ref().unwrap();
    assert_eq!(info.kind, "hfs");
    assert!(info.hybrid);
    check_except(&r, &mut img, &want, &["/Desktop DB", "/Desktop DF"]);
}

#[test]
fn oracle_hfsutils_volume() {
    if !tool("hformat") || !tool("hcopy") {
        eprintln!("hfsutils not installed; skipped");
        return;
    }
    let t = TempDir::new("hfs-hfsutils");
    let vol = t.path().join("v.hfs");
    fs::write(&vol, vec![0u8; 4 << 20]).unwrap();
    let home = t.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let h = |args: &[&str]| {
        let mut c = Command::new(args[0]);
        c.args(&args[1..]).env("HOME", &home);
        c
    };
    run(&mut h(&[
        "hformat",
        "-l",
        "Oracle Vol",
        vol.to_str().unwrap(),
    ]));
    run(&mut h(&["hmount", vol.to_str().unwrap()]));
    let src = t.path().join("src");
    let mut want = BTreeMap::new();
    run(&mut h(&["hmkdir", ":Folder"]));
    run(&mut h(&["hmkdir", ":Folder:Sub"]));
    fs::create_dir_all(&src).unwrap();
    for (i, (mac, shown, n)) in [
        (":read me", "/read me", 1234usize),
        (":Folder:a/b", "/Folder/a:b", 5000),
        (":Folder:Sub:big", "/Folder/Sub/big", 200_000),
        (":empty", "/empty", 0),
    ]
    .into_iter()
    .enumerate()
    {
        let f = src.join(format!("f{i}"));
        let data = noise(i as u64 + 900, n);
        fs::write(&f, &data).unwrap();
        run(&mut h(&["hcopy", "-r", f.to_str().unwrap(), mac]));
        want.insert(shown.to_string(), data);
    }
    // A Mac OS Roman name; hfsutils stores the argument's bytes as they are:
    // 0x8E e acute, 0xA9 copyright sign, 0xDB euro sign, 0xF0 U+F8FF.
    {
        use std::os::unix::ffi::OsStrExt;
        let f = src.join("roman");
        let data = noise(960, 700);
        fs::write(&f, &data).unwrap();
        let mac = std::ffi::OsStr::from_bytes(b":Caf\x8E \xA9\xDB\xF0");
        run(h(&["hcopy", "-r"]).arg(&f).arg(mac));
        want.insert("/Caf\u{e9} \u{a9}\u{20ac}\u{f8ff}".into(), data);
    }
    // A file with a resource fork, through MacBinary II.
    let fork_data = noise(950, 3000);
    let fork_rsrc = noise(951, 7000);
    let mb = src.join("withrsrc.bin");
    fs::write(
        &mb,
        macbinary("withrsrc", b"APPL", b"TEST", &fork_data, &fork_rsrc),
    )
    .unwrap();
    run(&mut h(&["hcopy", "-m", mb.to_str().unwrap(), ":withrsrc"]));
    want.insert("/withrsrc".into(), fork_data);
    run(&mut h(&["humount"]));
    let data = fs::read(&vol).unwrap();
    let (r, mut img) = hfs_view(&data, BadRanges::new());
    assert_eq!(r.listing, Some(Source::Hfs), "{:#?}", r.issues);
    let info = r.hfs.as_ref().unwrap();
    assert_eq!(info.kind, "hfs");
    assert_eq!(info.volume_name.as_deref(), Some("Oracle Vol"));
    let ad = entry(&r, "/._withrsrc").clone();
    want.insert(
        "/._withrsrc".into(),
        read_entry_data(&mut img, &ad, 1 << 20).unwrap(),
    );
    check_against(&r, &mut img, &want);
    let got = &want["/._withrsrc"];
    let hl = appledouble::HEADER_LEN as usize;
    assert_eq!(&got[50..58], b"APPLTEST");
    assert!(got[hl..] == noise(951, 7000)[..], "resource fork differs");
    entry(&r, "/Folder/Sub");
}

/// A MacBinary II file (header, data fork and resource fork, each padded to
/// 128 bytes), the input format of `hcopy -m`.
fn macbinary(name: &str, t: &[u8; 4], c: &[u8; 4], data: &[u8], rsrc: &[u8]) -> Vec<u8> {
    let mut h = vec![0u8; 128];
    h[1] = name.len() as u8;
    h[2..2 + name.len()].copy_from_slice(name.as_bytes());
    h[65..69].copy_from_slice(t);
    h[69..73].copy_from_slice(c);
    h[83..87].copy_from_slice(&(data.len() as u32).to_be_bytes());
    h[87..91].copy_from_slice(&(rsrc.len() as u32).to_be_bytes());
    h[122] = 129;
    h[123] = 129;
    // CRC-16/XMODEM (polynomial 0x1021, initial 0) of bytes 0..124.
    let mut crc: u16 = 0;
    for &b in &h[..124] {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    h[124..126].copy_from_slice(&crc.to_be_bytes());
    for part in [data, rsrc] {
        h.extend_from_slice(part);
        h.resize(h.len().next_multiple_of(128), 0);
    }
    h
}

#[test]
fn oracle_mkfs_hfsplus_empty_volumes() {
    if !tool("mkfs.hfsplus") && !Path::new("/usr/sbin/mkfs.hfsplus").exists() {
        eprintln!("hfsprogs not installed; skipped");
        return;
    }
    let mk = if tool("mkfs.hfsplus") {
        "mkfs.hfsplus"
    } else {
        "/usr/sbin/mkfs.hfsplus"
    };
    let t = TempDir::new("hfs-mkfs");
    for (args, kind, journaled) in [
        (vec!["-v", "Plain"], "hfs_plus", false),
        (vec!["-J", "-v", "Journaled"], "hfs_plus", true),
        (vec!["-s", "-v", "CaseSens"], "hfsx", false),
    ] {
        let vol = t.path().join(format!("{kind}{journaled}.img"));
        fs::write(&vol, vec![0u8; 32 << 20]).unwrap();
        run(Command::new(mk).args(&args).arg(&vol));
        let data = fs::read(&vol).unwrap();
        let (r, _) = hfs_view(&data, BadRanges::new());
        assert_eq!(
            r.listing,
            Some(Source::HfsPlus),
            "{args:?}: {:#?}",
            r.issues
        );
        let info = r.hfs.as_ref().unwrap();
        assert_eq!(info.kind, kind, "{args:?}");
        assert_eq!(info.journaled, journaled, "{args:?}");
        assert_eq!(info.volume_name.as_deref(), Some(args[args.len() - 1]));
        assert!(files_of(&r).is_empty(), "{:#?}", r.entries);
        assert!(
            r.issues.iter().all(|i| i.severity < Severity::Warning),
            "{args:?}: {:#?}",
            r.issues
        );
    }
}

/// A manual oracle: an HFS / HFS+ image filled through the kernel (mounted
/// read-write with sudo on a test machine) and the directory it was filled
/// from. `DS_HFS_ORACLE_IMG=img DS_HFS_ORACLE_SRC=dir cargo test ... -- --ignored`.
/// Optional: `DS_HFS_ORACLE_RSRC=dir` holds expected resource forks at the
/// same relative paths; `DS_HFS_ORACLE_SYMLINK=/path=target`.
#[test]
#[ignore = "needs DS_HFS_ORACLE_IMG and DS_HFS_ORACLE_SRC"]
fn oracle_image_from_env() {
    let (Ok(img), Ok(src)) = (
        std::env::var("DS_HFS_ORACLE_IMG"),
        std::env::var("DS_HFS_ORACLE_SRC"),
    ) else {
        eprintln!("DS_HFS_ORACLE_IMG / DS_HFS_ORACLE_SRC not set; skipped");
        return;
    };
    let data = fs::read(img).unwrap();
    let (r, mut im) = hfs_view(&data, BadRanges::new());
    eprintln!("{}", serde_json::to_string_pretty(&r.hfs).unwrap());
    for i in &r.issues {
        eprintln!("issue: {:?} {}", i.severity, i.message);
    }
    let want = tree_of(Path::new(&src));
    let files: Vec<String> = files_of(&r)
        .into_iter()
        .filter(|p| !p.rsplit('/').next().unwrap_or("").starts_with("._"))
        .collect();
    for p in files.iter().filter(|p| !want.contains_key(*p)) {
        eprintln!("listed, not in the source: {p:?}");
    }
    for p in want.keys() {
        assert!(files.contains(p), "{p:?} not listed; have {files:?}");
    }
    for (p, d) in &want {
        let e = entry(&r, p);
        assert_eq!(e.status, Status::Intact, "{p}");
        assert!(read_entry_data(&mut im, e, 1 << 30).unwrap() == *d, "{p}");
        if e.extents.len() > 8 {
            eprintln!("{p}: {} extents", e.extents.len());
        }
    }
    eprintln!("{} files match", want.len());
    if let Ok(rs) = std::env::var("DS_HFS_ORACLE_RSRC") {
        let forks = tree_of(Path::new(&rs));
        for (p, d) in &forks {
            let (dir, name) = p.rsplit_once('/').unwrap();
            let e = entry(&r, &format!("{dir}/._{name}"));
            let got = read_entry_data(&mut im, e, 1 << 30).unwrap();
            assert_eq!(&got[..4], &[0, 5, 0x16, 7]);
            assert!(
                got[appledouble::HEADER_LEN as usize..] == d[..],
                "{p} resource fork"
            );
        }
        eprintln!("{} resource forks match", forks.len());
    }
    if let Ok(l) = std::env::var("DS_HFS_ORACLE_SYMLINK") {
        let (p, target) = l.split_once('=').unwrap();
        let e = entry(&r, p);
        assert_eq!(e.kind, EntryKind::Symlink);
        assert!(e.notes.contains(&format!("symlink -> {target}")), "{e:?}");
        eprintln!("symlink matches");
    }
    let t = TempDir::new("hfs-oracle-env");
    let x = extract(&mut im, &r, t.path(), ExtractOptions::default()).unwrap();
    assert!(x.errors.is_empty(), "{x:#?}");
}
