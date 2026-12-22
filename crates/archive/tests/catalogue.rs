// SPDX-License-Identifier: GPL-3.0-or-later
//! Catalogue, search, duplicates, rebuild and exports over generated disc
//! folders (the layout `archive run` writes).

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_archive::catalogue::{self, Catalogue};
use drivesalvage_archive::export;
use drivesalvage_archive::fingerprint::{Fingerprint, TocTrack, Volume};
use drivesalvage_archive::model::{Damage, DiscRecord, Kind, State, FORMAT};
use drivesalvage_archive::search;
use drivesalvage_archive::Library;
use drivesalvage_salvage::testkit::{jpeg_encode, JpegSpec};
use serde_json::json;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-arch-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

fn photo(seed: u8) -> Vec<u8> {
    let (w, h) = (64usize, 48usize);
    let rgb: Vec<u8> = (0..w * h * 3)
        .map(|i| (i as u8).wrapping_mul(seed))
        .collect();
    jpeg_encode(w, h, &rgb, &JpegSpec::grey())
}

/// A disc folder like `archive run` leaves: record, file report, extraction
/// report and extracted files.
fn disc(lib: &Library, label: &str, files: &[(&str, Vec<u8>, &str, &str)], key: u64) -> PathBuf {
    let folder = lib.new_disc_folder(label).unwrap();
    let mut entries = Vec::new();
    let mut written = Vec::new();
    for (path, data, status, mtime) in files {
        let comps: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let mut out = folder.join("files");
        for c in &comps {
            out.push(c);
        }
        if *status == "intact" {
            fs::create_dir_all(out.parent().unwrap()).unwrap();
            fs::write(&out, data).unwrap();
            written
                .push(json!({"path": path, "output": out, "bytes": data.len(), "damaged": false}));
        }
        entries.push(json!({"path": path, "components": comps, "kind": "file",
            "size": data.len(), "status": status, "mtime": mtime}));
    }
    entries.push(
        json!({"path": "/DCIM", "components": ["DCIM"], "kind": "directory", "status": "intact"}),
    );
    fs::write(
        folder.join("file-report.json"),
        json!({"report": {"entries": entries, "summary": {}}}).to_string(),
    )
    .unwrap();
    fs::write(
        folder.join("extract-report.json"),
        json!({"result": {"written": written}}).to_string(),
    )
    .unwrap();
    let tracks = [TocTrack {
        number: 1,
        session: 1,
        start: 0,
        data: true,
    }];
    let vol = Volume {
        id: label.to_uppercase(),
        created: Some("2004-07-15T12:00:00+02:00".into()),
        blocks: 1000 + key as u32,
        ..Volume::default()
    };
    let fp = Fingerprint::new(
        "cd",
        1000 + key,
        &tracks,
        &[1000 + key as i64],
        Some(&vol),
        None,
    );
    let damaged = files.iter().any(|f| f.2 != "intact");
    let r = DiscRecord {
        format: FORMAT,
        id: lib.new_id(&fp).unwrap(),
        fingerprint: fp,
        label: label.into(),
        title: None,
        notes: None,
        medium: "cd".into(),
        profile: Some("CD-R".into()),
        content: "data".into(),
        sectors: 1000 + key,
        sector_size: 2352,
        size_bytes: (1000 + key) * 2048,
        sessions: Vec::new(),
        tracks: tracks.to_vec(),
        volume: Some(vol),
        archived: format!("2026-12-22T10:00:0{key}+01:00"),
        updated: "2026-12-22T10:00:00+01:00".into(),
        drives: vec!["DSTEST VIRTUAL OPTICAL".into()],
        state: if damaged {
            State::Damaged
        } else {
            State::Complete
        },
        verdict: if damaged {
            "1 file damaged".into()
        } else {
            "All files intact".into()
        },
        damage: Damage {
            damaged_files: u64::from(damaged),
            ..Damage::default()
        },
        runs: 1,
        read_seconds: 1.0,
        copy_of: None,
        export: Some(".".into()),
        image: Some(format!("{label}.cue")),
        image_sha256: None,
        protection: None,
    };
    lib.save_record(&folder, &r).unwrap();
    folder
}

fn no() -> bool {
    false
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}

#[test]
fn catalogue_search_duplicates_rebuild_export() {
    let root = tmp("cat");
    let lib = Library::open(&root, true).unwrap();
    let shared = b"the same letter on two discs".to_vec();
    let a = disc(
        &lib,
        "Holiday 2004",
        &[
            (
                "/DCIM/IMG_0001.JPG",
                photo(3),
                "intact",
                "2004-07-15T10:00:00Z",
            ),
            (
                "/DCIM/IMG_0002.JPG",
                photo(5),
                "intact",
                "2004-07-16T10:00:00Z",
            ),
            (
                "/letter.txt",
                shared.clone(),
                "intact",
                "2004-07-01T10:00:00Z",
            ),
        ],
        1,
    );
    let b = disc(
        &lib,
        "Wedding 2006",
        &[
            (
                "/VIDEO/CLIP.MPG",
                vec![7u8; 5000],
                "damaged",
                "2006-05-01T10:00:00Z",
            ),
            (
                "/copy of letter.txt",
                shared.clone(),
                "intact",
                "2006-05-01T10:00:00Z",
            ),
        ],
        2,
    );
    for f in [&a, &b] {
        catalogue::update(&lib, f, &no).unwrap();
    }
    let cat = Catalogue::load(&lib).unwrap();
    assert_eq!(cat.entries.len(), 2);
    let ea = &cat.entries[0];
    assert_eq!(ea.record.label, "Holiday 2004");
    assert_eq!(ea.file_count, 3);
    assert_eq!(ea.kinds.get(&Kind::Photo), Some(&2));
    assert_eq!(ea.first_date.as_deref(), Some("2004-07-01"));
    assert_eq!(ea.last_date.as_deref(), Some("2004-07-16"));
    let f = ea
        .files
        .iter()
        .find(|f| f.path == "/DCIM/IMG_0001.JPG")
        .unwrap();
    assert_eq!(
        f.sha256.as_deref().unwrap(),
        drivesalvage_archive::fsutil::sha256(&photo(3))
    );
    assert_eq!(ea.thumbnails.len(), 2, "one thumbnail per photo");
    for t in &ea.thumbnails {
        let png = fs::read(lib.catalogue_dir().join(&t.image)).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }
    let eb = &cat.entries[1];
    assert_eq!(eb.record.state, State::Damaged);
    let clip = eb.files.iter().find(|f| f.kind == Kind::Video).unwrap();
    assert_eq!(
        (clip.status.as_str(), clip.sha256.as_ref()),
        ("damaged", None)
    );
    assert_eq!(cat.retry_list().len(), 1);

    // Search: disc words, file words, dates and types.
    let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let hits = search::search(&cat.entries, &words(&["holiday"]), None);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].whole_disc);
    let hits = search::search(&cat.entries, &words(&["2004-07-16"]), None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].files.len(), 1);
    let hits = search::search(&cat.entries, &words(&["2004"]), Some(Kind::Photo));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].files.len(), 2);
    let hits = search::search(&cat.entries, &words(&["letter"]), None);
    assert_eq!(hits.len(), 2);
    assert!(search::search(&cat.entries, &words(&["wedding", "img_0001"]), None).is_empty());
    assert!(search::search(&cat.entries, &words(&["wedding"]), Some(Kind::Photo)).is_empty());

    // Duplicates: the letter is on both discs.
    let d = search::duplicates(&cat.entries);
    assert_eq!(d.files.len(), 1);
    assert_eq!(d.files[0].places.len(), 2);
    assert_eq!(d.redundant_bytes, shared.len() as u64);
    assert!(d.discs.is_empty());

    // Rebuild from the folders alone gives the same index and entries.
    let index = read(&lib.index_path());
    let entry_a = read(&lib.entry_path(&ea.record.id));
    fs::remove_dir_all(lib.catalogue_dir().join("discs")).unwrap();
    fs::remove_file(lib.index_path()).unwrap();
    let r = catalogue::rebuild(&lib, false, &no).unwrap();
    assert_eq!(r.discs, 2);
    assert_eq!(read(&lib.index_path()), index);
    assert_eq!(read(&lib.entry_path(&ea.record.id)), entry_a);
    // A disc folder that is gone drops out.
    let gone = cat.entries[1].record.id.clone();
    fs::remove_dir_all(&b).unwrap();
    let r = catalogue::rebuild(&lib, true, &no).unwrap();
    assert_eq!(r.removed_entries, vec![gone]);
    let cat = Catalogue::load(&lib).unwrap();
    assert_eq!(cat.entries.len(), 1);

    // HTML: inside the library, with thumbnails and file links.
    let html_dir = root.join("html");
    export::html(&lib, &cat.entries, &html_dir, false).unwrap();
    let html = read(&html_dir.join("index.html"));
    assert!(html.starts_with("<!DOCTYPE html>"));
    assert!(html.contains("Holiday 2004"));
    assert!(html.contains("href=\"../Holiday_2004-"));
    for t in &cat.entries[0].thumbnails {
        assert!(html_dir.join(&t.image).is_file());
        assert!(html.contains(&t.image));
    }
    assert!(
        export::html(&lib, &cat.entries, &html_dir, false).is_err(),
        "not empty"
    );
    export::html(&lib, &cat.entries, &html_dir, true).unwrap();
    let csv = export::csv(&cat.entries);
    assert_eq!(csv.lines().count(), 4);
    assert!(csv.contains(",/DCIM/IMG_0001.JPG,photo,"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ids_for_copies_and_same_disc_groups() {
    let root = tmp("ids");
    let lib = Library::open(&root, true).unwrap();
    let a = disc(&lib, "Same", &[("/a.txt", b"a".to_vec(), "intact", "")], 1);
    let ra: DiscRecord = serde_json::from_str(&read(&a.join("archive-disc.json"))).unwrap();
    // Another copy of the same disc gets -2.
    assert_eq!(lib.new_id(&ra.fingerprint).unwrap(), format!("{}-2", ra.id));
    assert_eq!(lib.matches(&ra.fingerprint).unwrap().len(), 1);
    let b = disc(&lib, "Same", &[("/a.txt", b"a".to_vec(), "intact", "")], 1);
    for f in [&a, &b] {
        catalogue::update(&lib, f, &no).unwrap();
    }
    let cat = Catalogue::load(&lib).unwrap();
    let d = search::duplicates(&cat.entries);
    assert_eq!(d.discs.len(), 1);
    assert_eq!(d.discs[0].discs.len(), 2);
    assert!(lib.find(&ra.id[..6]).is_err(), "ambiguous prefix");
    assert!(lib.find(&format!("{}-2", ra.id)).is_ok());
    fs::remove_dir_all(root).unwrap();
}
