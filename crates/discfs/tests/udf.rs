// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF 1.02 / 2.01 (VAT) / 2.50 (metadata partition) listings, bridge discs,
//! and damage to UDF structures.
//!
//! Provenance: our own tests; generated images only.

mod common;

use common::*;
use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile, Udf, MTIME};
use drivesalvage_discfs::{
    analyze_with, BadRanges, EntryKind, ExtentKind, Options, Severity, Source, Status, View, SECTOR,
};

const NAMES: [&str; 5] = [
    "/README.TXT",
    "/docs/Manual Long Name.pdf",
    "/docs/sub/deep/data.bin",
    "/empty.txt",
    "/small/tiny.cfg",
];

fn check_contents(b: &drivesalvage_discfs::testkit::Built) {
    let (r, mut img) = analyze_built(b, BadRanges::new());
    assert_eq!(r.listing, Some(Source::Udf));
    assert_eq!(file_paths(&r), NAMES);
    for (i, f) in sample_files().iter().enumerate() {
        let e = entry(&r, NAMES[i]);
        assert!(is_intact(e), "{e:?}");
        assert_eq!(e.size, Some(f.data.len() as u64));
        assert_eq!(content(&mut img, e), f.data, "{}", e.path);
        assert_eq!(e.mtime.as_deref(), Some(MTIME));
        assert_eq!(e.mode, Some(0o100644));
    }
    let tiny = entry(&r, "/small/tiny.cfg");
    assert_eq!(tiny.extents.len(), 1);
    assert_eq!(tiny.extents[0].kind, ExtentKind::Embedded);
    assert_eq!(entry(&r, "/emptydir").kind, EntryKind::Directory);
    assert_eq!(r.summary.directories, 5);
    assert!(
        r.issues.iter().all(|i| i.severity == Severity::Info),
        "{:#?}",
        r.issues
    );
}

#[test]
fn udf_102_physical_partition() {
    let b = build(&spec(false, false, false, Some(Udf::V102)));
    check_contents(&b);
    let (r, _) = analyze_built(&b, BadRanges::new());
    let u = r.udf.as_ref().unwrap();
    assert_eq!(u.revision.as_deref(), Some("1.02"));
    assert_eq!(u.nsr.as_deref(), Some("NSR02"));
    assert_eq!(u.logical_volume_id.as_deref(), Some("Sample Disc"));
    assert_eq!(u.file_set_id.as_deref(), Some("FILESET"));
    assert_eq!(u.anchor_sector, Some(256));
    assert_eq!(u.partitions.len(), 1);
    assert_eq!(u.partitions[0].kind, "physical");
    assert_eq!(r.recognition, ["BEA01", "NSR02", "TEA01"]);
    assert!(r.iso9660.is_none());
}

#[test]
fn udf_250_metadata_partition_and_mirror() {
    let b = build(&spec(false, false, false, Some(Udf::V250Metadata)));
    check_contents(&b);
    let (r, _) = analyze_built(&b, BadRanges::new());
    let u = r.udf.as_ref().unwrap();
    assert_eq!(u.revision.as_deref(), Some("2.50"));
    assert_eq!(u.nsr.as_deref(), Some("NSR03"));
    assert_eq!(u.partitions[1].kind, "metadata (main file ok, mirror ok)");

    // The main copy of /docs's entry and of its directory stream are lost: the
    // mirror supplies them.
    let fe = b.udf_entries["/docs"];
    let st = b.udf_dirs["/docs"][0];
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(fe, 1), (st, 1)]));
    assert_eq!(r.summary.intact_files, 5, "{:#?}", r.issues);
    assert_eq!(r.udf.as_ref().unwrap().mirror_reads, 2);
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("metadata mirror")));

    // Both copies lost: /docs is unreadable and says so.
    let (main, _) = b.metadata.unwrap().0;
    let (mirror, _) = b.metadata.unwrap().1;
    let mfe = mirror + (fe - main);
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(fe, 1), (mfe, 1)]));
    let d = entry(&r, "/docs");
    assert!(matches!(&d.status, Status::Unknown { reason } if reason.contains("unreadable")));
    assert_eq!(r.summary.unreadable_directories, 1);
    assert_eq!(r.summary.files, 3);

    // The metadata file's own entry is lost: the mirror file takes over.
    let meta_fe = mirror + b.metadata.unwrap().1 .1;
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(meta_fe, 1)]));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("using the metadata mirror file")));
}

#[test]
fn udf_201_virtual_partition() {
    let b = build(&spec(false, false, false, Some(Udf::V201Vat)));
    check_contents(&b);
    let (r, _) = analyze_built(&b, BadRanges::new());
    let u = r.udf.as_ref().unwrap();
    assert_eq!(u.revision.as_deref(), Some("2.01"));
    assert!(
        u.partitions[1].kind.starts_with("virtual (VAT, "),
        "{:?}",
        u.partitions
    );

    // Without the VAT, the virtual partition is unusable and that is reported.
    let last = b.image.len() as u64 / SECTOR - 1;
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(last, 1)]));
    assert_eq!(r.listing, None);
    assert!(r.issues.iter().any(|i| i.message.contains("no VAT found")));
}

#[test]
fn bridge_disc_cross_check_agrees() {
    let b = build(&spec(true, true, false, Some(Udf::V102)));
    check_contents(&b);
    let (r, _) = analyze_built(&b, BadRanges::new());
    assert!(r.iso9660.is_some() && r.udf.is_some());
    assert_eq!(r.recognition, ["CD001", "BEA01", "NSR02", "TEA01"]);
    let c = r.cross_check.as_ref().unwrap();
    assert_eq!(c.iso_view, Some(Source::Joliet));
    assert_eq!((c.compared, c.agree), (5, 5));
    assert!(c.mismatches.is_empty() && c.only_in_iso.is_empty() && c.only_in_udf.is_empty());
}

#[test]
fn bridge_disc_cross_check_reports_mismatches() {
    let b = build(&spec(true, false, false, Some(Udf::V102)));
    let mut b2 = b.clone();
    // Move README.TXT's ISO 9660 extent one sector on (both byte orders).
    let rec = b.iso_records["/README.TXT"] as usize;
    let loc = u32::from_le_bytes(b2.image[rec + 2..rec + 6].try_into().unwrap()) + 1;
    b2.image[rec + 2..rec + 6].copy_from_slice(&loc.to_le_bytes());
    b2.image[rec + 6..rec + 10].copy_from_slice(&loc.to_be_bytes());
    let (r, _) = analyze_built(&b2, BadRanges::new());
    let c = r.cross_check.as_ref().unwrap();
    assert_eq!(c.iso_view, Some(Source::Iso9660));
    assert_eq!((c.compared, c.agree), (5, 4));
    assert_eq!(c.mismatches.len(), 1);
    assert_eq!(c.mismatches[0].path, "/README.TXT");
    assert!(
        c.mismatches[0].reason.starts_with("extents:"),
        "{:?}",
        c.mismatches
    );
    assert!(r
        .issues
        .iter()
        .any(|i| i.area == "bridge" && i.message.contains("disagree")));
}

fn twins_spec(joliet: bool, rock_ridge: bool) -> Spec {
    Spec {
        files: vec![
            TestFile::new("Foo.txt", noise(10, 3000)),
            TestFile::new("foo.txt", noise(11, 5000)),
            TestFile::new("Dir/a.bin", noise(12, 100)),
            TestFile::new("dir/A.bin", noise(13, 2100)),
            TestFile::new("unique.txt", noise(14, 10)),
        ],
        dirs: Vec::new(),
        iso: true,
        joliet,
        rock_ridge,
        udf: Some(Udf::V102),
        volume_id: "Twins".into(),
    }
}

#[test]
fn bridge_cross_check_keeps_names_differing_only_in_case_apart() {
    // Rock Ridge and Joliet keep the case, as UDF does: matched exactly.
    for (joliet, rr, view) in [
        (false, true, Source::RockRidge),
        (true, false, Source::Joliet),
    ] {
        let (r, _) = analyze_built(&build(&twins_spec(joliet, rr)), BadRanges::new());
        let c = r.cross_check.as_ref().unwrap();
        assert_eq!(c.iso_view, Some(view));
        assert_eq!((c.compared, c.agree), (5, 5), "{c:#?}");
        assert!(c.mismatches.is_empty() && c.only_in_iso.is_empty() && c.only_in_udf.is_empty());
        assert!(
            !r.issues.iter().any(|i| i.area == "bridge"),
            "{:#?}",
            r.issues
        );
    }
    // Plain ISO 9660 upper-cases names: Foo.txt and foo.txt are both FOO.TXT
    // there, so neither can be paired; unique.txt still pairs by case.
    let (r, _) = analyze_built(&build(&twins_spec(false, false)), BadRanges::new());
    let c = r.cross_check.as_ref().unwrap();
    assert_eq!(c.iso_view, Some(Source::Iso9660));
    assert_eq!((c.compared, c.agree), (1, 1), "{c:#?}");
    assert!(c.mismatches.is_empty(), "{c:#?}");
    assert_eq!((c.only_in_udf_count, c.only_in_iso_count), (4, 4));
    assert!(!r.issues.iter().any(|i| i.message.contains("disagree")));
}

#[test]
fn iso_only_disc_does_not_report_a_missing_udf_anchor() {
    let mut b = build(&spec(true, false, true, None));
    let n = b.image.len() as u64 / SECTOR;
    // Sector 256 looks like a damaged anchor (tag identifier 2, bad checksum):
    // on an ISO 9660-only disc that is just data.
    let s = 256 * SECTOR as usize;
    b.image[s] = 2;
    b.image[s + 4] = 0x55;
    for bad in [
        BadRanges::new(),
        BadRanges::from_sectors([(256, 1), (n - 1, 1)]),
    ] {
        let (r, _) = analyze_built(&b, bad);
        assert_eq!(r.recognition, ["CD001"]);
        assert!(r.udf.is_none());
        assert!(!r.issues.iter().any(|i| i.area == "udf"), "{:#?}", r.issues);
        assert_eq!(r.listing, Some(Source::RockRidge));
    }
    // Asked for the UDF view: the missing anchor is the answer, as an error.
    let mut img = open(&b, BadRanges::new());
    let r = analyze_with(
        &mut img,
        Options {
            view: View::Udf,
            ..Options::default()
        },
    );
    assert_eq!(r.listing, None);
    assert!(r.issues.iter().any(|i| i.area == "udf"
        && i.severity == Severity::Error
        && i.message.contains("no readable UDF anchor")));
    assert!(r
        .issues
        .iter()
        .any(|i| i.sector == Some(256) && i.message.contains("bad tag checksum")));
    // Part of the recognition sequence unreadable: UDF presence is unknown,
    // said once, as information.
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(17, 1)]));
    let udf: Vec<_> = r.issues.iter().filter(|i| i.area == "udf").collect();
    assert_eq!(udf.len(), 1, "{udf:#?}");
    assert_eq!(udf[0].severity, Severity::Info);
}

#[test]
fn udf_anchor_is_used_when_the_recognition_sequence_is_blank() {
    let mut b = build(&spec(false, false, false, Some(Udf::V102)));
    b.image[16 * SECTOR as usize..19 * SECTOR as usize].fill(0);
    let (r, _) = analyze_built(&b, BadRanges::new());
    assert!(r.recognition.is_empty());
    assert_eq!(r.listing, Some(Source::Udf));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r
        .issues
        .iter()
        .any(|i| i.severity == Severity::Warning && i.message.contains("does not announce UDF")));
}

#[test]
fn unreadable_udf_file_entry_is_resolved_from_iso() {
    let b = build(&spec(true, true, false, Some(Udf::V102)));
    let fe = b.udf_entries["/docs/sub/deep/data.bin"];
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(fe, 1)]));
    assert_eq!(r.listing, Some(Source::Udf));
    let e = entry(&r, "/docs/sub/deep/data.bin");
    assert!(is_intact(e));
    assert_eq!(e.source, Source::Joliet);
    assert!(e
        .notes
        .iter()
        .any(|n| n.contains("extents taken from ISO 9660 Joliet")));
    assert_eq!(r.summary.unknown_files, 0);

    // UDF alone: the file is listed (its name is in the directory) but unknown.
    let b = build(&spec(false, false, false, Some(Udf::V102)));
    let fe = b.udf_entries["/docs/sub/deep/data.bin"];
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(fe, 1)]));
    let e = entry(&r, "/docs/sub/deep/data.bin");
    assert!(
        matches!(&e.status, Status::Unknown { reason } if reason.contains(&format!("sector {fe}")))
    );
    assert_eq!(e.size, None);
    assert_eq!(r.summary.unknown_files, 1);
    assert!(r
        .issues
        .iter()
        .any(|i| i.severity == Severity::Error && i.sector == Some(fe)));
}

#[test]
fn corrupt_file_entry_fails_its_crc() {
    let b = build(&spec(false, false, false, Some(Udf::V102)));
    let fe = b.udf_entries["/README.TXT"] as usize;
    let mut b2 = b.clone();
    b2.image[fe * 2048 + 60] ^= 0x40; // inside the information length
    let (r, _) = analyze_built(&b2, BadRanges::new());
    let e = entry(&r, "/README.TXT");
    assert!(
        matches!(&e.status, Status::Unknown { reason } if reason.contains("CRC")),
        "{e:?}"
    );
}

#[test]
fn damaged_directory_stream_resynchronises() {
    let mut files: Vec<TestFile> = (0..120)
        .map(|i| {
            TestFile::new(
                &format!("big/file-with-a-longish-name-{i:03}.dat"),
                noise(i, 10),
            )
        })
        .collect();
    files.push(TestFile::new("other.txt", noise(500, 10)));
    let s = Spec {
        files,
        iso: false,
        udf: Some(Udf::V102),
        ..Spec::default()
    };
    let b = build(&s);
    let stream = &b.udf_dirs["/big"];
    assert!(stream.len() >= 4, "{stream:?}");
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(stream[1], 1)]));
    let lost: Vec<_> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Lost)
        .collect();
    assert_eq!(lost.len(), 1, "{lost:#?}");
    assert_eq!(
        lost[0].path,
        format!("/big/<unreadable directory data at sector {}>", stream[1])
    );
    let listed = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File && e.path.starts_with("/big/"))
        .count();
    // One sector holds about 2048 / 72 = 28 FIDs; those (and the one crossing
    // into the next sector) are lost, the rest are found again.
    assert!((85..=95).contains(&listed), "{listed}");
    assert!(file_paths(&r).contains(&"/big/file-with-a-longish-name-119.dat".to_string()));
    assert!(file_paths(&r).contains(&"/other.txt".to_string()));
    assert!(matches!(entry(&r, "/big").status, Status::Damaged { .. }));
}

#[test]
fn anchor_and_descriptor_sequence_fallbacks() {
    let b = build(&spec(false, false, false, Some(Udf::V102)));
    let n = b.image.len() as u64 / SECTOR;
    // Anchor at 256 lost: the one in the last sector is used.
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(256, 1)]));
    assert_eq!(r.udf.as_ref().unwrap().anchor_sector, Some(n - 1));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r.issues.iter().any(|i| i.sector == Some(256)));
    // Main volume descriptor sequence lost: the reserve is used.
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(32, 4)]));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r.issues.iter().any(|i| i.message.contains("reserve")));
    // Both anchors lost: no UDF tree from the descriptors, clearly reported;
    // the tree is rebuilt from the file entries found by scanning.
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(256, 1), (n - 1, 1)]));
    assert_eq!(r.listing, Some(Source::Udf));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r.entries.iter().all(|e| e.reconstructed));
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("no readable UDF anchor")));
}

#[test]
fn lost_file_set_descriptor_falls_back_to_iso() {
    let b = build(&spec(true, true, false, Some(Udf::V102)));
    let (r, _) = analyze_built(&b, BadRanges::from_sectors([(b.fsd.unwrap(), 1)]));
    assert_eq!(r.listing, Some(Source::Joliet));
    assert_eq!(r.summary.intact_files, 5);
    assert!(r
        .issues
        .iter()
        .any(|i| i.message.contains("file set descriptor")));
}
