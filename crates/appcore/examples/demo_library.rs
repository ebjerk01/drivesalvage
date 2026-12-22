// SPDX-License-Identifier: GPL-3.0-or-later
//! A small made-up disc library for screenshots of the library check: three
//! archived data discs (generated images and files, no real disc), one of
//! them with an extracted file that changed afterwards (bit rot).
//! Usage: demo_library DIR  (prints `library: DIR`)
//!
//! Provenance: original code.

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_archive::catalogue;
use drivesalvage_archive::fingerprint::{Fingerprint, TocTrack};
use drivesalvage_archive::fsutil::sha256;
use drivesalvage_archive::model::{Damage, DiscRecord, State, FORMAT};
use drivesalvage_archive::Library;
use serde_json::json;

fn disc(lib: &Library, label: &str, key: u64) -> PathBuf {
    let folder = lib.new_disc_folder(label).expect("disc folder");
    let sectors = 2048u32;
    let iso: Vec<u8> = (0..sectors * 2048)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 ^ key as u8)
        .collect();
    fs::write(folder.join(format!("{label}.iso")), &iso).expect("image");
    fs::write(
        folder.join(format!("{label}.sha256")),
        format!("{}  {label}.iso\n", sha256(&iso)),
    )
    .expect("sha256");
    let files = [
        ("/README.TXT", b"Photos from the trip.\n".to_vec()),
        ("/DCIM/IMG_0001.JPG", vec![key as u8; 300_000]),
        ("/DCIM/IMG_0002.JPG", vec![key as u8 ^ 0x55; 280_000]),
    ];
    let (mut entries, mut written) = (Vec::new(), Vec::new());
    for (path, data) in &files {
        let comps: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let mut out = folder.join("files");
        for c in &comps {
            out.push(c);
        }
        fs::create_dir_all(out.parent().expect("parent")).expect("dir");
        fs::write(&out, data).expect("file");
        written.push(json!({"path": path, "output": out, "damaged": false}));
        entries.push(json!({"path": path, "components": comps, "kind": "file",
            "size": data.len(), "status": "intact"}));
    }
    fs::write(
        folder.join("file-report.json"),
        json!({"report": {"entries": entries}}).to_string(),
    )
    .expect("file report");
    fs::write(
        folder.join("extract-report.json"),
        json!({"result": {"written": written}}).to_string(),
    )
    .expect("extract report");
    let tracks = [TocTrack {
        number: 1,
        session: 1,
        start: 0,
        data: true,
    }];
    let fp = Fingerprint::new(
        "cd",
        u64::from(sectors) + key,
        &tracks,
        &[i64::from(sectors) + key as i64],
        None,
        None,
    );
    let r = DiscRecord {
        format: FORMAT,
        id: lib.new_id(&fp).expect("id"),
        fingerprint: fp,
        label: label.into(),
        title: None,
        notes: None,
        protection: None,
        medium: "cd".into(),
        profile: None,
        content: "data".into(),
        sectors: u64::from(sectors),
        sector_size: 2048,
        size_bytes: iso.len() as u64,
        sessions: Vec::new(),
        tracks: tracks.to_vec(),
        volume: None,
        archived: format!("2026-11-0{key}T10:00:00+01:00"),
        updated: format!("2026-11-0{key}T10:00:00+01:00"),
        drives: Vec::new(),
        state: State::Complete,
        verdict: "All sectors read".into(),
        damage: Damage::default(),
        runs: 1,
        read_seconds: 60.0,
        copy_of: None,
        export: Some(".".into()),
        image: Some(format!("{label}.iso")),
        image_sha256: Some(sha256(&iso)),
    };
    lib.save_record(&folder, &r).expect("record");
    folder
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).expect("usage: demo_library DIR"));
    let lib = Library::open(&root, true).expect("library");
    disc(&lib, "HOLIDAY_2024", 1);
    let b = disc(&lib, "FAMILY_PHOTOS", 2);
    disc(&lib, "TAXES_2023", 3);
    catalogue::rebuild(&lib, false, &|| false).expect("catalogue");
    // Bit rot: one picture changed after it was archived.
    let rotten: &Path = &b.join("files/DCIM/IMG_0002.JPG");
    let mut data = fs::read(rotten).expect("read");
    data[123_456] ^= 0x10;
    fs::write(rotten, data).expect("write");
    println!("library: {}", root.display());
}
