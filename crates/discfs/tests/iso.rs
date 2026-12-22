// SPDX-License-Identifier: GPL-3.0-or-later
//! ISO 9660, Joliet and Rock Ridge listings, with and without damage.
//!
//! Provenance: our own tests; generated images only.

mod common;

use common::*;
use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile, MTIME};
use drivesalvage_discfs::{
    analyze, BadRanges, ByteRange, EntryKind, ExtentKind, Severity, Source, Status, SECTOR,
};

#[test]
fn plain_iso_lists_every_file_with_its_extents() {
    let b = build(&spec(true, false, false, None));
    let (r, mut img) = analyze_built(&b, BadRanges::new());
    assert_eq!(r.listing, Some(Source::Iso9660));
    assert_eq!(
        file_paths(&r),
        [
            "/DOCS/MANUAL LONG NAME.PDF",
            "/DOCS/SUB/DEEP/DATA.BIN",
            "/EMPTY.TXT",
            "/README.TXT",
            "/SMALL/TINY.CFG"
        ]
    );
    let iso = r.iso9660.as_ref().unwrap();
    assert_eq!(iso.volume_id.as_deref(), Some("SAMPLE DISC"));
    assert_eq!(iso.block_size, 2048);
    assert!(!iso.rock_ridge);
    assert_eq!(iso.joliet_level, None);
    let e = entry(&r, "/DOCS/MANUAL LONG NAME.PDF");
    assert_eq!(e.size, Some(3 * 2048 + 17));
    assert_eq!(e.extents.len(), 1);
    let (s, n) = b.data["/docs/Manual Long Name.pdf"][0];
    assert_eq!(e.extents[0].start_sector, Some(s));
    assert_eq!(e.extents[0].sectors, 4);
    assert_eq!(e.extents[0].length, n);
    assert_eq!(e.mtime.as_deref(), Some(MTIME));
    assert_eq!(content(&mut img, e), noise(2, 3 * 2048 + 17));
    assert_eq!(entry(&r, "/EMPTY.TXT").extents.len(), 0);
    assert_eq!(entry(&r, "/EMPTYDIR").kind, EntryKind::Directory);
    let s = &r.summary;
    assert_eq!((s.files, s.intact_files, s.directories), (5, 5, 5));
    assert_eq!(s.total_bytes, 1000 + 3 * 2048 + 17 + 10 * 2048 + 100);
    assert!(
        r.issues.iter().all(|i| i.severity < Severity::Error),
        "{:?}",
        r.issues
    );
    assert!(r.cross_check.is_none());
}

#[test]
fn joliet_names_are_preferred() {
    let b = build(&spec(true, true, false, None));
    let (r, mut img) = analyze_built(&b, BadRanges::new());
    assert_eq!(r.listing, Some(Source::Joliet));
    assert_eq!(r.iso9660.as_ref().unwrap().joliet_level, Some(3));
    assert_eq!(
        r.iso9660.as_ref().unwrap().joliet_volume_id.as_deref(),
        Some("Sample Disc")
    );
    let e = entry(&r, "/docs/sub/deep/data.bin");
    assert_eq!(content(&mut img, e), noise(3, 10 * 2048));
    assert!(file_paths(&r).contains(&"/docs/Manual Long Name.pdf".to_string()));
}

#[test]
fn rock_ridge_names_modes_and_continuation_areas() {
    let long = format!("{}.txt", "very-long-name-".repeat(8));
    let mut s = spec(true, true, true, None);
    s.files
        .push(TestFile::new(&format!("docs/{long}"), noise(9, 5000)));
    let b = build(&s);
    let (r, mut img) = analyze_built(&b, BadRanges::new());
    assert_eq!(r.listing, Some(Source::RockRidge));
    assert!(r.iso9660.as_ref().unwrap().rock_ridge);
    let e = entry(&r, &format!("/docs/{long}"));
    assert_eq!(content(&mut img, e), noise(9, 5000));
    assert_eq!(e.mode, Some(0o100644));
    assert_eq!(e.mtime.as_deref(), Some(MTIME));
    assert_eq!(entry(&r, "/docs").mode, Some(0o040755));
    assert!(r.issues.is_empty(), "{:?}", r.issues);

    // The continuation area is lost: the name falls back to ISO 9660, with a warning.
    let ce = b.rr_continuations[0];
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(ce, 1)]));
    assert!(r
        .issues
        .iter()
        .any(|i| i.area == "rock_ridge" && i.message.contains("continuation")));
    assert!(file_paths(&r)
        .iter()
        .any(|p| p.starts_with("/docs/VERY-LONG-NAME-")));
}

#[test]
fn multi_extent_and_interleaved_files() {
    let s = Spec {
        files: vec![
            TestFile::new("split.bin", noise(5, 5 * 2048 + 300)).split(2 * 2048, 3),
            TestFile::new("inter.bin", noise(6, 7 * 2048 + 1)).interleave(2, 1),
            TestFile::new("after.txt", noise(7, 10)),
        ],
        joliet: true,
        ..Spec::default()
    };
    let b = build(&s);
    let (r, mut img) = analyze_built(&b, BadRanges::new());
    let e = entry(&r, "/split.bin");
    assert_eq!(e.size, Some(5 * 2048 + 300));
    assert_eq!(e.extents.len(), 3);
    assert!(e
        .notes
        .iter()
        .any(|n| n.contains("multi-extent (3 sections)")));
    assert_eq!(content(&mut img, e), noise(5, 5 * 2048 + 300));
    let e = entry(&r, "/inter.bin");
    assert_eq!(e.extents.len(), 4);
    assert!(e
        .notes
        .iter()
        .any(|n| n.contains("interleaved (file unit 2, gap 1)")));
    assert_eq!(content(&mut img, e), noise(6, 7 * 2048 + 1));
    assert_eq!(content(&mut img, entry(&r, "/after.txt")), noise(7, 10));

    // Damage inside the second section of the split file and in a gap of the
    // interleaved one (which belongs to no file).
    let split = &b.data["/split.bin"];
    let inter = &b.data["/inter.bin"];
    let bad = BadRanges::from_sectors([(split[1].0 + 1, 1), (inter[0].0 + 2, 1)]);
    let (r, _) = analyze_built(&b, bad);
    assert_eq!(
        entry(&r, "/split.bin").status,
        Status::Damaged {
            bad_byte_ranges: vec![ByteRange::new(3 * 2048, 4 * 2048)],
            bad_bytes: 2048
        }
    );
    assert!(is_intact(entry(&r, "/inter.bin")));
}

#[test]
fn damaged_file_data_is_located_to_the_byte() {
    let b = build(&spec(true, true, false, None));
    let secs = data_sectors(&b, "/docs/sub/deep/data.bin");
    // Half of sector 3 and all of sector 4 of the file, through a byte-exact map.
    let start = secs[3] * SECTOR + 1024;
    let bad = BadRanges::from_ranges([ByteRange::new(start, (secs[4] + 1) * SECTOR)]);
    let (r, _) = analyze_built(&b, bad);
    let e = entry(&r, "/docs/sub/deep/data.bin");
    assert_eq!(
        e.status,
        Status::Damaged {
            bad_byte_ranges: vec![ByteRange::new(3 * 2048 + 1024, 5 * 2048)],
            bad_bytes: 3072
        }
    );
    let s = &r.summary;
    assert_eq!(
        (s.files, s.intact_files, s.damaged_files, s.unknown_files),
        (5, 4, 1, 0)
    );
    assert_eq!(s.bad_bytes_in_files, 3072);
    assert_eq!(s.damaged_file_bytes, 10 * 2048);
    assert_eq!(r.unrescued_bytes, 3072);
}

#[test]
fn truncated_image_marks_the_tail_as_lost() {
    let b = build(&spec(true, false, false, None));
    let last = data_sectors(&b, "/docs/sub/deep/data.bin");
    let mut b2 = b.clone();
    b2.image.truncate((last[8] * SECTOR) as usize);
    let (r, _) = analyze_built(&b2, BadRanges::new());
    // The directories come later on this layout, so they are gone too, but the
    // descriptors and the root may survive; at least nothing panics and the loss
    // is reported.
    assert!(r
        .issues
        .iter()
        .any(|i| i.severity == Severity::Error || i.message.contains("truncated")));
}

#[test]
fn unreadable_directory_sector_is_reported_and_filled_from_the_other_tree() {
    // ISO only: the lost directory shows up as a lost area.
    let b = build(&spec(true, false, false, None));
    let docs = b.iso_dirs["/docs"];
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(docs, 1)]));
    let lost: Vec<_> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Lost)
        .collect();
    assert_eq!(lost.len(), 1);
    assert_eq!(
        lost[0].path,
        format!("/DOCS/<unreadable directory sector {docs}>")
    );
    assert!(matches!(lost[0].status, Status::Unknown { .. }));
    assert_eq!(r.summary.lost_areas, 1);
    assert!(!file_paths(&r).iter().any(|p| p.starts_with("/DOCS/")));
    assert!(matches!(entry(&r, "/DOCS").status, Status::Damaged { .. }));
    assert!(r
        .issues
        .iter()
        .any(|i| i.severity == Severity::Error && i.sector == Some(docs)));

    // Joliet + primary: the Joliet directory is lost, the primary tree fills in.
    let b = build(&spec(true, true, false, None));
    let jdocs = b.joliet_dirs["/docs"];
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(jdocs, 1)]));
    assert_eq!(r.listing, Some(Source::Joliet));
    let e = entry(&r, "/DOCS/MANUAL LONG NAME.PDF");
    assert_eq!(e.source, Source::Iso9660);
    assert!(e
        .notes
        .iter()
        .any(|n| n.contains("listed only by ISO 9660")));
    assert!(is_intact(entry(&r, "/DOCS/SUB/DEEP/DATA.BIN")));
    // Good directories are not duplicated from the primary tree.
    assert!(!file_paths(&r).contains(&"/SMALL/TINY.CFG".to_string()));
}

#[test]
fn unreadable_primary_descriptor_falls_back_to_joliet() {
    let b = build(&spec(true, true, false, None));
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(16, 1)]));
    assert_eq!(r.listing, Some(Source::Joliet));
    assert_eq!(r.summary.files, 5);
    assert!(r
        .issues
        .iter()
        .any(|i| i.sector == Some(16) && i.severity == Severity::Error));

    let b = build(&spec(true, false, false, None));
    let bad = BadRanges::from_sectors([(16, 1)]);
    let mut img = open(&b, bad.clone());
    let r = drivesalvage_discfs::analyze_with(
        &mut img,
        drivesalvage_discfs::Options {
            scan: drivesalvage_discfs::ScanMode::Never,
            ..Default::default()
        },
    );
    assert_eq!(r.listing, None);
    assert!(r.entries.is_empty());
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("no readable ISO 9660 or UDF file tree")));
    // By default the directories are found by scanning instead.
    let (r, _) = analyze_built(&b, bad);
    assert_eq!(r.listing, Some(Source::Iso9660));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r.entries.iter().all(|e| e.reconstructed));
    assert!(r.scan.as_ref().is_some_and(|s| s.entries_added > 0));
}

#[test]
fn image_offset_and_mapfile() {
    let b = build(&spec(true, true, false, None));
    let mut shifted = vec![0xEEu8; 2 * 2048];
    shifted.extend_from_slice(&b.image);
    let secs = data_sectors(&b, "/README.TXT");
    // The mapfile describes the image file, so positions include the offset.
    let off = 2 * SECTOR;
    let bad_pos = secs[0] * SECTOR + off;
    let size = shifted.len() as u64;
    let map = drivesalvage_image::Mapfile::parse(&format!(
        "0 + 1\n0x0 {bad_pos:#x} +\n{bad_pos:#x} 0x200 -\n{:#x} {:#x} +\n",
        bad_pos + 0x200,
        size - bad_pos - 0x200
    ))
    .unwrap();
    let mut img = drivesalvage_discfs::DiscImage::new(
        std::io::Cursor::new(shifted),
        off,
        BadRanges::from_mapfile(&map, off),
    )
    .unwrap();
    let r = analyze(&mut img);
    assert_eq!(r.summary.files, 5);
    assert_eq!(
        entry(&r, "/README.TXT").status,
        Status::Damaged {
            bad_byte_ranges: vec![ByteRange::new(0, 0x200)],
            bad_bytes: 0x200
        }
    );
    let x = &entry(&r, "/docs/Manual Long Name.pdf").extents[0];
    assert_eq!(x.kind, ExtentKind::Data);
}

#[test]
fn a_later_session_is_read_with_absolute_locations() {
    // A second session: its descriptor set sits at its first track + 16, while
    // the directories and files it points to stay at absolute disc sectors.
    // Simulated by moving the descriptor set of a built image to a later
    // "session start" and leaving none at sector 16.
    use drivesalvage_discfs::{analyze_with, DiscImage, Options};
    use std::io::Cursor;
    let b = build(&spec(true, true, false, None));
    let mut img = b.image.clone();
    let sec = SECTOR as usize;
    let s2 = img.len() as u64 / SECTOR + 100;
    img.resize(((s2 + 16 + 8) * SECTOR) as usize, 0);
    let mut k = 16u64;
    loop {
        let from = k as usize * sec;
        let d = img[from..from + sec].to_vec();
        assert_eq!(&d[1..6], b"CD001", "sector {k}");
        let to = (s2 + k) as usize * sec;
        img[to..to + sec].copy_from_slice(&d);
        img[from..from + sec].fill(0);
        k += 1;
        if d[0] == 255 {
            break;
        }
    }
    let open = || DiscImage::new(Cursor::new(img.clone()), 0, BadRanges::new()).unwrap();
    let never = Options {
        scan: drivesalvage_discfs::ScanMode::Never,
        ..Options::default()
    };
    assert!(analyze_with(&mut open(), never).listing.is_none());
    let mut d = open();
    let r = analyze_with(
        &mut d,
        Options {
            session_start: s2,
            ..Options::default()
        },
    );
    assert_eq!(r.listing, Some(Source::Joliet));
    assert_eq!(r.iso9660.as_ref().unwrap().pvd_sector, Some(s2 + 16));
    assert_eq!(r.summary.intact_files, 5);
    let e = r
        .entries
        .iter()
        .find(|e| e.path.ends_with("data.bin"))
        .unwrap();
    assert_eq!(content(&mut d, e), noise(3, 10 * 2048));
}
