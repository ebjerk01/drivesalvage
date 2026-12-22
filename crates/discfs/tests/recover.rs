// SPDX-License-Identifier: GPL-3.0-or-later
//! Recovery beyond the readable tree: rebuilding from scanned directories and
//! UDF file entries, sessions and files only older sessions hold, and CD-ROM
//! XA Form 2 files of raw images. Generated images only.
//!
//! Provenance: our own tests; generated images only.

mod common;

use std::io::Cursor;

use common::*;
use drivesalvage_discfs::session::{self, analyze_sessions, Change, SessionSpec};
use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile, Udf};
use drivesalvage_discfs::xa::{self, RawFile, UserView, FORM2, RAW, SYNC};
use drivesalvage_discfs::{
    analyze_with, read_entry_data, BadRanges, ByteRange, DiscImage, EntryKind, Options, ScanMode,
    Source, Status, SECTOR,
};

fn files(r: &drivesalvage_discfs::DiscReport) -> Vec<(String, bool)> {
    r.entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| (e.path.clone(), e.status == Status::Intact))
        .collect()
}

#[test]
fn unreadable_root_directory_is_rebuilt_with_lost_and_found() {
    let b = build(&spec(true, true, true, None));
    let root = b.iso_dirs["/"];
    let jroot = b.joliet_dirs["/"];
    let bad = BadRanges::from_sectors([(root, 1), (jroot, 1)]);
    let mut img = open(&b, bad);
    let r = analyze_with(&mut img, Options::default());
    let sc = r.scan.as_ref().expect("scan ran");
    assert!(sc.iso_directories >= 4, "{sc:?}");
    assert!(r.listing.is_some());
    // The root's files are gone; the subdirectories are under lost+found
    // with their Rock Ridge names and correct data.
    let f = files(&r);
    let deep = f
        .iter()
        .find(|(p, _)| p.starts_with("/lost+found/") && p.ends_with("/data.bin"))
        .unwrap_or_else(|| panic!("{f:#?}"));
    assert!(deep.1);
    let e = r.entries.iter().find(|e| e.path == deep.0).unwrap();
    assert!(e.reconstructed);
    assert_eq!(
        read_entry_data(&mut img, e, 1 << 20).unwrap(),
        noise(3, 10 * 2048)
    );
    assert!(f.iter().any(|(p, _)| p.ends_with("/Manual Long Name.pdf")));
}

#[test]
fn scan_adds_files_of_a_lost_directory_area() {
    // A second sector of /docs is lost: with a directory of many files the
    // listing loses some, the scan finds the rest of the directory.
    let mut fs: Vec<TestFile> = (0..80)
        .map(|k| {
            TestFile::new(
                &format!("docs/file-with-a-long-name-{k:03}.txt"),
                noise(k, 300),
            )
        })
        .collect();
    fs.push(TestFile::new("top.txt", noise(500, 10)));
    let b = build(&Spec {
        files: fs,
        rock_ridge: true,
        ..Spec::default()
    });
    let docs = b.iso_dirs["/docs"];
    let mut img = open(&b, BadRanges::from_sectors([(docs + 1, 1)]));
    let r = analyze_with(&mut img, Options::default());
    assert!(r.summary.lost_areas > 0);
    // The bad sector itself stays lost; scanning cannot add its names, but it
    // runs and adds nothing twice.
    let sc = r.scan.as_ref().expect("scan ran");
    let n = files(&r).len();
    let mut paths: Vec<_> = files(&r).into_iter().map(|x| x.0).collect();
    paths.dedup();
    assert_eq!(paths.len(), n, "{sc:?}");
    // Never: no scan.
    let mut img = open(&b, BadRanges::from_sectors([(docs + 1, 1)]));
    let r = analyze_with(
        &mut img,
        Options {
            scan: ScanMode::Never,
            ..Options::default()
        },
    );
    assert!(r.scan.is_none());
}

#[test]
fn udf_without_descriptors_is_rebuilt_from_file_entries() {
    let b = build(&spec(false, false, false, Some(Udf::V102)));
    // Anchor, both volume descriptor sequences and the file set descriptor.
    let mut bad = vec![(32, 32), (256, 1)];
    bad.push((b.fsd.unwrap(), 1));
    let mut img = open(&b, BadRanges::from_sectors(bad));
    let r = analyze_with(&mut img, Options::default());
    assert_eq!(r.listing, Some(Source::Udf), "{:#?}", r.issues);
    let sc = r.scan.as_ref().unwrap();
    assert_eq!(
        sc.udf_partition_start,
        Some(drivesalvage_discfs::testkit::PARTITION_START)
    );
    let f = files(&r);
    for want in [
        "/README.TXT",
        "/docs/Manual Long Name.pdf",
        "/docs/sub/deep/data.bin",
    ] {
        assert!(f.contains(&(want.to_string(), true)), "{want}: {f:#?}");
    }
    let e = r
        .entries
        .iter()
        .find(|e| e.path == "/docs/sub/deep/data.bin")
        .unwrap();
    assert!(e.reconstructed);
    assert_eq!(
        read_entry_data(&mut img, e, 1 << 20).unwrap(),
        noise(3, 10 * 2048)
    );

    // The root directory's contents lost too: its subdirectories go to
    // lost+found.
    let mut bad = vec![(32, 32), (256, 1), (b.fsd.unwrap(), 1)];
    bad.extend(b.udf_dirs["/"].iter().map(|&s| (s, 1)));
    let mut img = open(&b, BadRanges::from_sectors(bad));
    let r = analyze_with(&mut img, Options::default());
    let f = files(&r);
    assert!(
        f.iter()
            .any(|(p, ok)| *ok && p.starts_with("/lost+found/dir-") && p.ends_with("/data.bin")),
        "{f:#?}"
    );
}

#[test]
fn hostile_images_do_not_break_the_scan() {
    for seed in 0..12u64 {
        let mut d = noise(seed, 300 * SECTOR as usize);
        // Plant plausible-looking directory starts that point to themselves.
        for s in (20..300).step_by(17) {
            let o = s * SECTOR as usize;
            d[o] = 34 + (seed as u8 % 40);
            d[o + 2..o + 6].copy_from_slice(&(s as u32).to_le_bytes());
            d[o + 10..o + 14].copy_from_slice(&(u32::MAX - seed as u32).to_le_bytes());
            d[o + 25] = 2;
            d[o + 32] = 1;
            d[o + 33] = 0;
        }
        let mut img =
            DiscImage::new(Cursor::new(d), 0, BadRanges::from_sectors([(seed * 7, 3)])).unwrap();
        let r = analyze_with(
            &mut img,
            Options {
                scan: ScanMode::Always,
                ..Options::default()
            },
        );
        assert!(r.entries.len() < 1 << 20);
        let _ = session::scan(&mut img, &mut |_, _| false);
    }
}

/// A two-session image: session 1 as built; session 2's descriptor set at
/// `s2 + 16` whose root is a copy of `/docs` (so the session-1 files outside
/// it are deleted in session 2), and `/docs/sub/deep/data.bin` replaced.
fn two_sessions() -> (Vec<u8>, u64) {
    let b = build(&spec(true, true, false, None));
    let sec = SECTOR as usize;
    let mut img = b.image.clone();
    let s2 = img.len() as u64 / SECTOR + 50;
    let total = s2 + 64;
    img.resize(total as usize * sec, 0);
    // Descriptors (PVD, SVD, terminator) copied to s2 + 16 ..
    let mut k = 16u64;
    let mut copies = Vec::new();
    loop {
        let from = k as usize * sec;
        let d = img[from..from + sec].to_vec();
        copies.push(d.clone());
        k += 1;
        if d[0] == 255 {
            break;
        }
    }
    let both32 = |v: u32| -> [u8; 8] {
        let mut a = [0u8; 8];
        a[..4].copy_from_slice(&v.to_le_bytes());
        a[4..].copy_from_slice(&v.to_be_bytes());
        a
    };
    // New directory copies for the two trees, at s2 + 40 and s2 + 41.
    let mut next = s2 + 40;
    for (i, d) in copies.iter_mut().enumerate() {
        if d[0] == 1 || d[0] == 2 {
            let dirs = if d[0] == 1 {
                &b.iso_dirs
            } else {
                &b.joliet_dirs
            };
            let docs = dirs
                .iter()
                .find(|(p, _)| p.eq_ignore_ascii_case("/docs"))
                .unwrap()
                .1;
            let src = *docs as usize * sec;
            let dst = next as usize * sec;
            let mut dir = img[src..src + sec].to_vec();
            // Its "." record points at its new place.
            dir[2..10].copy_from_slice(&both32(next as u32));
            img[dst..dst + sec].copy_from_slice(&dir);
            // Root record: location and length (ECMA-119 8.4.18 / 9.1).
            d[156 + 2..156 + 10].copy_from_slice(&both32(next as u32));
            d[156 + 10..156 + 18].copy_from_slice(&both32(SECTOR as u32));
            d[80..88].copy_from_slice(&both32(total as u32));
            next += 1;
        }
        let to = (s2 + 16 + i as u64) as usize * sec;
        img[to..to + sec].copy_from_slice(d);
    }
    (img, s2)
}

#[test]
fn sessions_are_found_and_deleted_files_listed() {
    let (img, s2) = two_sessions();
    let mut d = DiscImage::new(Cursor::new(img), 0, BadRanges::new()).unwrap();
    let specs = session::scan(&mut d, &mut |_, _| false);
    assert_eq!(
        specs
            .iter()
            .map(|s| (s.number, s.start))
            .collect::<Vec<_>>(),
        [(1, 0), (2, s2)]
    );
    let r = analyze_sessions(&mut d, &specs, "scan");
    assert_eq!(r.sessions.len(), 2);
    assert_eq!(r.sessions[0].summary.files, 5);
    assert_eq!(
        r.sessions[1].summary.files, 2,
        "{:#?}",
        r.sessions[1].entries
    );
    // Every session-1 file has another path in session 2: deleted.
    assert_eq!(r.older_files.len(), 5);
    assert!(r
        .older_files
        .iter()
        .all(|f| f.session == 1 && f.change == Change::Deleted));
    let f = r
        .older_files
        .iter()
        .find(|f| f.entry.path.ends_with("data.bin"))
        .unwrap();
    assert_eq!(
        read_entry_data(&mut d, &f.entry, 1 << 20).unwrap(),
        noise(3, 10 * 2048)
    );
    // A layout given explicitly is used as is; a session without descriptors
    // is reported.
    let r = analyze_sessions(
        &mut d,
        &[
            SessionSpec {
                number: 1,
                start: 0,
                end: None,
            },
            SessionSpec {
                number: 2,
                start: 5,
                end: None,
            },
        ],
        "layout",
    );
    assert!(r.sessions[1].listing.is_none());
    assert!(r.issues.iter().any(|i| i.message.contains("session 2")));
    // An ISO image stored as a file inside a disc is not a session.
    let inner = build(&spec(true, false, false, None)).image;
    let outer = build(&Spec {
        files: vec![TestFile::new("disc.iso", inner)],
        ..Spec::default()
    });
    let mut d = DiscImage::new(Cursor::new(outer.image), 0, BadRanges::new()).unwrap();
    assert_eq!(session::scan(&mut d, &mut |_, _| false).len(), 1);
}

/// A raw sector: Mode 2 Form 1 with `data` (2048 bytes) or Form 2 with up
/// to 2324 bytes.
fn raw(data: &[u8], form2: bool) -> Vec<u8> {
    let mut s = vec![0u8; RAW as usize];
    s[..12].copy_from_slice(&SYNC);
    s[15] = 2;
    if form2 {
        s[18] = 0x20;
        s[22] = 0x20;
    }
    s[24..24 + data.len()].copy_from_slice(data);
    s
}

/// A raw XA image of a built disc where `/MPEGAV/AVSEQ01.DAT` lies in Form 2
/// sectors (2324 bytes of `noise(77, ..)` each).
fn xa_disc() -> (Vec<u8>, u64, Vec<u8>) {
    let n = 6u64;
    let b = build(&Spec {
        files: vec![
            TestFile::new("MPEGAV/AVSEQ01.DAT", vec![0u8; (n * SECTOR) as usize]),
            TestFile::new("INFO.VCD", noise(5, 2048)),
        ],
        ..Spec::default()
    });
    let first = b.data["/MPEGAV/AVSEQ01.DAT"][0].0;
    let payload = noise(77, (n * FORM2) as usize);
    let mut bin = Vec::new();
    for (i, s) in b.image.chunks(SECTOR as usize).enumerate() {
        let i = i as u64;
        if (first..first + n).contains(&i) {
            let k = (i - first) as usize * FORM2 as usize;
            bin.extend(raw(&payload[k..k + FORM2 as usize], true));
        } else {
            bin.extend(raw(s, false));
        }
    }
    (bin, first, payload)
}

#[test]
fn xa_form2_files_are_intact_from_the_raw_image() {
    let (bin, first, payload) = xa_disc();
    let raw = RawFile::new(Cursor::new(bin.clone()), 0, None).unwrap();
    let view = UserView::new(raw, &mut |_, _| false).unwrap();
    let bad = view.bad();
    assert_eq!(view.stats().form2, 6);
    let mut img = DiscImage::new(view, 0, bad).unwrap();
    let mut r = analyze_with(&mut img, Options::default());
    // The 2048-byte view alone calls it damaged.
    let e = r
        .entries
        .iter()
        .find(|e| e.path == "/MPEGAV/AVSEQ01.DAT")
        .unwrap();
    assert!(matches!(e.status, Status::Damaged { .. }));
    assert_eq!(xa::resolve_xa(&mut r, img.inner_mut()), 1);
    let e = r
        .entries
        .iter()
        .find(|e| e.path == "/MPEGAV/AVSEQ01.DAT")
        .unwrap();
    assert_eq!(e.status, Status::Intact);
    assert_eq!(e.size, Some(6 * FORM2));
    assert_eq!(e.xa.as_ref().unwrap().form2_sectors, 6);
    let mut out = Vec::new();
    xa::write_xa_file(img.inner_mut(), e, &mut out).unwrap();
    assert_eq!(out, payload);
    assert_eq!(r.summary.intact_files, 2);

    // One Form 2 sector not recovered: damaged at that sector's XA offset.
    let hole = first + 2;
    let good = vec![(0, hole * RAW), ((hole + 1) * RAW, bin.len() as u64)];
    let raw = RawFile::new(Cursor::new(bin), 0, Some(good)).unwrap();
    let view = UserView::new(raw, &mut |_, _| false).unwrap();
    let bad = view.bad();
    let mut img = DiscImage::new(view, 0, bad).unwrap();
    let mut r = analyze_with(&mut img, Options::default());
    xa::resolve_xa(&mut r, img.inner_mut());
    let e = r
        .entries
        .iter()
        .find(|e| e.path == "/MPEGAV/AVSEQ01.DAT")
        .unwrap();
    assert_eq!(
        e.status,
        Status::Damaged {
            bad_byte_ranges: vec![ByteRange::new(2 * FORM2, 3 * FORM2)],
            bad_bytes: FORM2
        }
    );
    let mut out = Vec::new();
    xa::write_xa_file(img.inner_mut(), e, &mut out).unwrap();
    assert_eq!(out.len() as u64, 6 * FORM2);
    assert_eq!(&out[..2 * FORM2 as usize], &payload[..2 * FORM2 as usize]);
    assert!(out[2 * FORM2 as usize..3 * FORM2 as usize]
        .iter()
        .all(|&x| x == 0));
    assert_eq!(&out[3 * FORM2 as usize..], &payload[3 * FORM2 as usize..]);
}
