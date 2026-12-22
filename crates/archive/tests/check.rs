// SPDX-License-Identifier: GPL-3.0-or-later
//! The library bit-rot check over generated disc folders: clean, changed,
//! missing and unreadable files, ECC create/verify/repair of an image,
//! older-than and sample selection, stop and resume.

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use drivesalvage_archive::catalogue;
use drivesalvage_archive::check::{self, Hooks, Options, Problem, Repair};
use drivesalvage_archive::fingerprint::{Fingerprint, TocTrack};
use drivesalvage_archive::fsutil::sha256;
use drivesalvage_archive::model::{Damage, DiscRecord, State, FORMAT};
use drivesalvage_archive::Library;
use serde_json::json;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-arch-check-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

/// A disc folder with an ISO image (and its `.sha256`) and two extracted
/// files.
fn disc(lib: &Library, label: &str, key: u64) -> PathBuf {
    let folder = lib.new_disc_folder(label).unwrap();
    let iso: Vec<u8> = (0..256 * 2048u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 ^ key as u8)
        .collect();
    fs::write(folder.join(format!("{label}.iso")), &iso).unwrap();
    fs::write(
        folder.join(format!("{label}.sha256")),
        format!("{}  {label}.iso\n", sha256(&iso)),
    )
    .unwrap();
    let files = [
        ("/A.TXT", b"alpha".to_vec()),
        ("/DIR/B.JPG", vec![7u8; 5000]),
    ];
    let mut entries = Vec::new();
    let mut written = Vec::new();
    for (path, data) in &files {
        let comps: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let mut out = folder.join("files");
        for c in &comps {
            out.push(c);
        }
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, data).unwrap();
        written.push(json!({"path": path, "output": out, "damaged": false}));
        entries.push(json!({"path": path, "components": comps, "kind": "file",
            "size": data.len(), "status": "intact"}));
    }
    fs::write(
        folder.join("file-report.json"),
        json!({"report": {"entries": entries}}).to_string(),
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
    let fp = Fingerprint::new("cd", 256 + key, &tracks, &[256 + key as i64], None, None);
    let r = DiscRecord {
        format: FORMAT,
        id: lib.new_id(&fp).unwrap(),
        fingerprint: fp,
        label: label.into(),
        title: None,
        notes: None,
        protection: None,
        medium: "cd".into(),
        profile: None,
        content: "data".into(),
        sectors: 256,
        sector_size: 2048,
        size_bytes: iso.len() as u64,
        sessions: Vec::new(),
        tracks: tracks.to_vec(),
        volume: None,
        archived: format!("2026-12-22T10:00:0{key}+01:00"),
        updated: "2026-12-22T10:00:00+01:00".into(),
        drives: Vec::new(),
        state: State::Complete,
        verdict: "All sectors read".into(),
        damage: Damage::default(),
        runs: 1,
        read_seconds: 1.0,
        copy_of: None,
        export: Some(".".into()),
        image: Some(format!("{label}.iso")),
        image_sha256: Some(sha256(&iso)),
    };
    lib.save_record(&folder, &r).unwrap();
    folder
}

fn no() -> bool {
    false
}

fn run(lib: &Library, o: &Options) -> check::Report {
    check::run(
        lib,
        o,
        &mut Hooks {
            stop: &no,
            progress: &mut |_| {},
        },
    )
    .unwrap()
}

fn setup(name: &str) -> (PathBuf, Library, PathBuf, PathBuf) {
    let root = tmp(name);
    let lib = Library::open(&root, true).unwrap();
    let a = disc(&lib, "Holiday", 1);
    let b = disc(&lib, "Taxes", 2);
    catalogue::rebuild(&lib, false, &no).unwrap();
    (root, lib, a, b)
}

#[test]
fn clean_then_bit_rot_is_found() {
    let (root, lib, a, b) = setup("rot");
    let r = run(&lib, &Options::default());
    assert!(r.ok() && !r.cancelled && !r.resumed, "{r:?}");
    assert_eq!((r.discs_checked, r.files), (2, 6));
    let last = check::last_check(&a).unwrap();
    assert!(last.ok && last.files == 3);
    assert_eq!(check::last_checks(&lib).unwrap().len(), 2);

    // Rot: one changed file, one missing, the image changed.
    fs::write(a.join("files/A.TXT"), b"alphA").unwrap();
    fs::remove_file(b.join("files/DIR/B.JPG")).unwrap();
    let mut iso = fs::read(b.join("Taxes.iso")).unwrap();
    iso[5000] ^= 0x40;
    fs::write(b.join("Taxes.iso"), &iso).unwrap();
    let r = run(&lib, &Options::default());
    assert_eq!((r.changed, r.missing, r.unreadable), (2, 1, 0), "{r:?}");
    assert_eq!(r.discs.len(), 2);
    let tb = r.discs.iter().find(|d| d.name == "Taxes").unwrap();
    let img = tb.findings.iter().find(|f| f.what == "image").unwrap();
    assert_eq!(img.problem, Problem::Changed);
    assert!(img.path.ends_with("Taxes.iso"));
    let gone = tb.findings.iter().find(|f| f.what == "file").unwrap();
    assert_eq!(
        (gone.problem, gone.disc_path.as_deref()),
        (Problem::Missing, Some("/DIR/B.JPG"))
    );
    assert!(tb.ecc.is_none(), "no ECC data for this image");
    assert!(!check::last_check(&b).unwrap().ok);

    // Unreadable (permissions; not as root, which reads anything).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = a.join("files/A.TXT");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&p).is_err() {
            let r = run(
                &lib,
                &Options {
                    discs: vec![
                        lib.records()
                            .unwrap()
                            .into_iter()
                            .find(|(_, r)| r.label == "Holiday")
                            .unwrap()
                            .1
                            .id,
                    ],
                    no_images: true,
                    ..Options::default()
                },
            );
            assert_eq!((r.unreadable, r.discs_checked, r.files), (1, 1, 2), "{r:?}");
        }
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ecc_create_verify_and_repair_a_copy() {
    let (root, lib, _a, b) = setup("ecc");
    let r = run(
        &lib,
        &Options {
            create_ecc: Some(32),
            ..Options::default()
        },
    );
    assert_eq!(r.ecc_created, 2, "{r:?}");
    assert!(b.join("Taxes.iso.ecc").is_file());
    // Again: nothing to create.
    let r = run(
        &lib,
        &Options {
            create_ecc: Some(32),
            ..Options::default()
        },
    );
    assert_eq!(r.ecc_created, 0);

    let good = fs::read(b.join("Taxes.iso")).unwrap();
    let mut bad = good.clone();
    for x in &mut bad[10 * 2048..11 * 2048] {
        *x = 0;
    }
    fs::write(b.join("Taxes.iso"), &bad).unwrap();
    let r = run(&lib, &Options::default());
    let d = &r.discs[0];
    let e = d.ecc.as_ref().unwrap();
    assert!(e.source.ends_with("Taxes.iso.ecc"));
    assert!(
        e.damaged_blocks >= 1 && e.repairable_blocks == e.damaged_blocks,
        "{e:?}"
    );
    assert_eq!(r.repairable.len(), 1);
    assert!(e.repaired.is_none());

    let r = run(
        &lib,
        &Options {
            repair: Repair::Copy { force: false },
            ..Options::default()
        },
    );
    let e = r.discs[0].ecc.as_ref().unwrap();
    assert_eq!(e.repaired_matches, Some(true), "{e:?}");
    assert_eq!(fs::read(b.join("Taxes.repaired.iso")).unwrap(), good);
    assert_eq!(
        fs::read(b.join("Taxes.iso")).unwrap(),
        bad,
        "original untouched"
    );
    // The copy exists: refused without force.
    let r = run(
        &lib,
        &Options {
            repair: Repair::Copy { force: false },
            ..Options::default()
        },
    );
    assert!(r.discs[0].ecc.as_ref().unwrap().error.is_some());
    // In place (the CLI asks for --force).
    let r = run(
        &lib,
        &Options {
            repair: Repair::InPlace,
            ..Options::default()
        },
    );
    assert_eq!(
        r.discs[0].ecc.as_ref().unwrap().repaired_matches,
        Some(true)
    );
    assert_eq!(fs::read(b.join("Taxes.iso")).unwrap(), good);
    assert!(run(&lib, &Options::default()).ok());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn selection_stop_and_resume() {
    let (root, lib, _a, _b) = setup("sel");
    let r = run(
        &lib,
        &Options {
            sample: Some(1),
            ..Options::default()
        },
    );
    assert_eq!(
        (r.discs_chosen, r.discs_skipped, r.discs_checked),
        (1, 1, 1)
    );
    // The disc never checked goes first next time.
    let first = check::last_checks(&lib).unwrap();
    let r = run(
        &lib,
        &Options {
            sample: Some(1),
            ..Options::default()
        },
    );
    assert_eq!(r.discs_checked, 1);
    assert_eq!(check::last_checks(&lib).unwrap().len(), 2);
    assert_eq!(first.len(), 1);
    // Everything was checked today: --older-than 1 leaves nothing to do.
    let r = run(
        &lib,
        &Options {
            older_than_days: Some(1),
            ..Options::default()
        },
    );
    assert_eq!((r.discs_chosen, r.discs_skipped), (0, 2));

    // Stop during the first disc: the report says so and keeps the state.
    let calls = Cell::new(0);
    let stop_now = AtomicUsize::new(0);
    let stop = || stop_now.load(Ordering::Relaxed) > 0;
    let r = check::run(
        &lib,
        &Options::default(),
        &mut Hooks {
            stop: &stop,
            progress: &mut |p| {
                calls.set(calls.get() + 1);
                if p.disc == 2 {
                    stop_now.store(1, Ordering::Relaxed);
                }
            },
        },
    )
    .unwrap();
    assert!(r.cancelled && r.discs_checked == 1, "{r:?}");
    assert_eq!(check::unfinished(&lib), Some((1, 2)));
    let r = run(&lib, &Options::default());
    assert!(r.resumed && !r.cancelled && r.discs_checked == 2, "{r:?}");
    assert_eq!(check::unfinished(&lib), None);
    // A restart throws an unfinished check away.
    let r = run(
        &lib,
        &Options {
            restart: true,
            ..Options::default()
        },
    );
    assert!(!r.resumed);
    assert!(check::run(
        &lib,
        &Options {
            discs: vec!["nope".into()],
            ..Options::default()
        },
        &mut Hooks {
            stop: &no,
            progress: &mut |_| {}
        }
    )
    .is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn data_file_of_a_cue_image() {
    let root = tmp("cue");
    let lib = Library::open(&root, true).unwrap();
    let f = disc(&lib, "Music", 3);
    let (_, mut r) = lib.records().unwrap().remove(0);
    r.image = Some("Music.cue".into());
    fs::remove_file(f.join("Music.sha256")).unwrap();
    fs::write(
        f.join("Music.cue"),
        "FILE \"Music.bin\" BINARY\n  TRACK 01 AUDIO\n",
    )
    .unwrap();
    assert_eq!(check::image_data_file(&f, &r).unwrap(), f.join("Music.bin"));
    fs::write(f.join("Music.cue"), "FILE \"../../etc/passwd\" BINARY\n").unwrap();
    assert_eq!(check::image_data_file(&f, &r), None);
    fs::write(f.join("Music.sha256"), "abc  Music.img\n").unwrap();
    assert_eq!(check::image_data_file(&f, &r).unwrap(), f.join("Music.img"));
    fs::remove_dir_all(root).unwrap();
}
