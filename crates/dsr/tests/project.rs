// SPDX-License-Identifier: GPL-3.0-or-later
//! Project tests: the life cycle with two simulated drives, crash safety, forward
//! compatibility, checksums, imports, opt-in data. Generated data only.
//!
//! Provenance: our own tests; generated data only.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::{user_data, Mode, SECTOR_SIZE};
use drivesalvage_dsr::fsutil::{write_atomic_stage, CrashPoint};
use drivesalvage_dsr::manifest::PassSettings;
use drivesalvage_dsr::project::MANIFEST;
use drivesalvage_dsr::{
    verify, CreateOptions, DriveInfo, Error, ExportKind, ExportPaths, ImageImport, MergeOptions,
    Options, Project,
};
use drivesalvage_image::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use drivesalvage_merge::store::ext;
use drivesalvage_merge::{
    c2_len, c2_set, Extension, ReadSample, Record, RecordMeta, SampleStore, SourceId,
};
use serde_json::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "drivesalvage-dsr-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn join(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const N: i64 = 100;

fn cooked(lba: i64) -> Vec<u8> {
    (0..2048)
        .map(|i| (lba as usize * 31 + i * 7) as u8)
        .collect()
}

fn rec(lba: i64, pass: u32, drive: &str, data: Option<Vec<u8>>) -> Record {
    let src = SourceId::new(drive, 0, "read10");
    let sample = match data {
        Some(b) => ReadSample::data(lba, pass, src, b, None),
        None => ReadSample::failed(lba, pass, src, Some((3, 0x11, 0))),
    };
    Record {
        sample,
        meta: RecordMeta::now(),
    }
}

/// A cooked project read by drive A (bad at 40..60) and drive B (good at
/// 45..55 only).
fn two_drive_project(root: &Path) -> Project {
    let mut o = CreateOptions::new("dvd", 2048);
    o.lba_range = Some([0, N]);
    let mut p = Project::create(root, &o).unwrap();
    let a = p
        .ensure_drive(&DriveInfo::identity("ACME DVD-A 1.0"))
        .unwrap();
    let pa = p
        .begin_pass(
            "read",
            Some(a),
            PassSettings {
                read_method: Some("read10".into()),
                speed_requested_kbps: Some(0),
                ..PassSettings::default()
            },
        )
        .unwrap();
    let recs = (0..N)
        .map(|l| {
            rec(
                l,
                pa,
                "ACME DVD-A 1.0",
                (!(40..60).contains(&l)).then(|| cooked(l)),
            )
        })
        .collect();
    p.add_records(recs).unwrap();
    p.end_pass(pa).unwrap();
    p.commit().unwrap();
    let b = p
        .ensure_drive(&DriveInfo::identity("OTHER BD-B 2.0"))
        .unwrap();
    let pb = p
        .begin_pass("read", Some(b), PassSettings::default())
        .unwrap();
    assert_ne!(pa, pb);
    let recs = (40..60)
        .map(|l| {
            rec(
                l,
                pb,
                "OTHER BD-B 2.0",
                (45..55).contains(&l).then(|| cooked(l)),
            )
        })
        .collect();
    p.add_records(recs).unwrap();
    p.end_pass(pb).unwrap();
    p.commit().unwrap();
    p
}

fn map_statuses(path: &Path, ss: u64) -> Vec<char> {
    let m = Mapfile::load(path).unwrap();
    m.blocks
        .iter()
        .flat_map(|b| std::iter::repeat_n(b.status.as_char(), (b.size / ss) as usize))
        .collect()
}

#[test]
fn create_two_drives_merge_export_verify() {
    let t = TempDir::new("life");
    let root = t.join("disc.dsr");
    let mut p = two_drive_project(&root);
    assert_eq!(p.manifest().passes.len(), 2);
    assert_eq!(p.manifest().drives.len(), 2);
    assert_eq!(p.total_records(), 120);
    let recs = p.records(50).unwrap();
    assert_eq!(recs.len(), 2);
    assert!(
        recs.iter().all(|r| r.meta.time_us > 0),
        "records are timestamped"
    );

    let m = p.merge(&MergeOptions::default()).unwrap();
    assert_eq!(m.summary.sectors, N as u64);
    assert_eq!(m.summary.recovered(), 90);
    assert_eq!(m.resolved.generation, 1);
    assert!(p.resolved_is_current());
    let report = fs::read_to_string(root.join(&m.resolved.path).join("report.jsonl")).unwrap();
    let l50: Value = serde_json::from_str(report.lines().nth(50).unwrap()).unwrap();
    assert_eq!(l50["class"], "verified");
    assert_eq!(l50["contributors"][0]["drive"], "OTHER BD-B 2.0");
    drop(p);

    // Export from a read-only open.
    let p = Project::open_read_only(&root).unwrap();
    let img = t.join("disc.iso");
    let map = t.join("disc.map");
    let rep = p
        .export(
            ExportKind::Image,
            &ExportPaths {
                image: img.clone(),
                mapfile: map.clone(),
            },
        )
        .unwrap();
    assert_eq!(rep.not_recovered, 10);
    assert!(!rep.stale);
    let bytes = fs::read(&img).unwrap();
    let st = map_statuses(&map, 2048);
    for l in 0..N {
        let good = !(40..45).contains(&l) && !(55..60).contains(&l);
        assert_eq!(st[l as usize], if good { '+' } else { '-' }, "LBA {l}");
        if good {
            assert_eq!(&bytes[l as usize * 2048..][..2048], cooked(l).as_slice());
        }
    }
    // Outputs are never overwritten; BIN/CUE needs raw sectors.
    let again = p.export(
        ExportKind::Image,
        &ExportPaths {
            image: img.clone(),
            mapfile: t.join("x.map"),
        },
    );
    assert!(matches!(again, Err(Error::Invalid(_))));
    assert!(p
        .export(
            ExportKind::Cue,
            &ExportPaths {
                image: t.join("x.cue"),
                mapfile: t.join("x.map"),
            },
        )
        .is_err());

    let v = verify(&root).unwrap();
    assert!(v.ok(), "{:?}", v.errors);
    assert!(v.warnings.is_empty(), "{:?}", v.warnings);
    assert!(v.events >= 4);

    // A writable open while another is held is refused.
    let held = Project::open(&root).unwrap();
    assert!(matches!(Project::open(&root), Err(Error::Locked(_))));
    drop(held);
    Project::open(&root).unwrap();
}

#[test]
fn raw_cd_bin_cue_and_user_data() {
    let t = TempDir::new("raw");
    let root = t.join("cd.dsr");
    let mut rng = Rng::new(9);
    let disc: Vec<[u8; SECTOR_SIZE]> = (0..40)
        .map(|l| random_sector(&mut rng, Mode::Mode1, l))
        .collect();
    let mut p = Project::create(&root, &CreateOptions::new("cd", 2352)).unwrap();
    let d = p.ensure_drive(&DriveInfo::identity("SIM CD 1")).unwrap();
    let pass = p
        .begin_pass("read", Some(d), PassSettings::default())
        .unwrap();
    let src = SourceId::new("SIM CD 1", 0, "read-cd-raw-c2");
    let mut recs = Vec::new();
    for (l, s) in disc.iter().enumerate() {
        let mut bytes = s.to_vec();
        let mut c2 = vec![0u8; c2_len(SECTOR_SIZE)];
        if l == 7 {
            // Damaged, flagged: needs the second read below.
            for (i, b) in bytes.iter_mut().enumerate().take(900).skip(100) {
                *b ^= 0x5a;
                c2_set(&mut c2, i, true);
            }
        }
        recs.push(Record {
            sample: ReadSample::data(l as i64, pass, src.clone(), bytes, Some(c2)),
            meta: RecordMeta::now(),
        });
    }
    let mut c2 = vec![0u8; c2_len(SECTOR_SIZE)];
    let mut bytes = disc[7].to_vec();
    for (i, b) in bytes.iter_mut().enumerate().take(1800).skip(1000) {
        *b ^= 0x33;
        c2_set(&mut c2, i, true);
    }
    recs.push(Record {
        sample: ReadSample::data(7, pass, src.clone(), bytes, Some(c2)),
        meta: RecordMeta::now(),
    });
    p.add_records(recs).unwrap();
    p.commit().unwrap();
    let m = p.merge(&MergeOptions::default()).unwrap();
    assert_eq!(m.summary.recovered(), 40);
    assert_eq!(m.resolved.checker, "cd-edc-ecc");

    let cue = t.join("cd.cue");
    let rep = p
        .export(
            ExportKind::Cue,
            &ExportPaths {
                image: cue.clone(),
                mapfile: t.join("cd.bin.map"),
            },
        )
        .unwrap();
    assert_eq!(rep.sectors, 40);
    let text = fs::read_to_string(&cue).unwrap();
    assert!(text.contains("TRACK 01 MODE1/2352"), "{text}");
    let bin = fs::read(t.join("cd.bin")).unwrap();
    assert_eq!(bin, disc.concat());
    assert!(rep.dropped.iter().any(|d| d.contains("track structure")));

    let iso = t.join("cd.iso");
    let rep = p
        .export(
            ExportKind::UserData,
            &ExportPaths {
                image: iso.clone(),
                mapfile: t.join("cd.iso.map"),
            },
        )
        .unwrap();
    assert_eq!(rep.sector_size, 2048);
    let want: Vec<u8> = disc.iter().flat_map(|s| user_data(s).to_vec()).collect();
    assert_eq!(fs::read(&iso).unwrap(), want);
    assert!(verify(&root).unwrap().ok());
}

#[test]
fn torn_tail_and_uncommitted_records_are_recovered() {
    let t = TempDir::new("torn");
    let root = t.join("p.dsr");
    let mut p = two_drive_project(&root);
    let committed = p.manifest().observations[0].committed_bytes;
    let log = root.join(&p.manifest().observations[0].path);
    // A third pass is written but the process "dies" before committing, in the
    // middle of a record.
    let pc = p.next_pass_id();
    p.add_pass(drivesalvage_dsr::Pass {
        id: pc,
        drive: Some(0),
        kind: "read".into(),
        log: p.active_log().to_string(),
        started: None,
        ended: None,
        samples: 0,
        settings: PassSettings::default(),
        source: None,
        extra: Default::default(),
    })
    .unwrap();
    p.add_records(
        (55..60)
            .map(|l| rec(l, pc, "ACME DVD-A 1.0", Some(cooked(l))))
            .collect(),
    )
    .unwrap();
    p.log_mut().unwrap().sync().unwrap();
    drop(p); // no commit: the manifest does not list pass `pc`
    let mut f = OpenOptions::new().append(true).open(&log).unwrap();
    f.write_all(b"SMPL\x40\x00\x00\x00torn").unwrap();
    drop(f);

    let v = verify(&root).unwrap();
    assert!(v.ok(), "{:?}", v.errors);
    assert!(
        v.warnings.iter().any(|w| w.contains("torn last record")),
        "{:?}",
        v.warnings
    );
    assert!(v
        .warnings
        .iter()
        .any(|w| w.contains("after the committed data")));
    assert_eq!(v.logs[0].records, 125);
    assert_eq!(v.logs[0].committed_records, 120);

    let mut p = Project::open(&root).unwrap();
    let notes = p.notes().join("\n");
    assert!(notes.contains("torn last record"), "{notes}");
    assert!(notes.contains("adopted 5 records"), "{notes}");
    assert_eq!(p.total_records(), 125);
    let adopted = p.manifest().pass(pc).unwrap();
    assert_eq!((adopted.kind.as_str(), adopted.samples), ("adopted", 5));
    let m = p.merge(&MergeOptions::default()).unwrap();
    assert_eq!(m.summary.recovered(), 95);
    drop(p);
    let v = verify(&root).unwrap();
    assert!(
        v.ok() && v.warnings.is_empty(),
        "{:?} {:?}",
        v.errors,
        v.warnings
    );

    // Committed data cut short: the writable open refuses and nothing is
    // truncated; verify reports it.
    let len = fs::metadata(&log).unwrap().len();
    let f = OpenOptions::new().write(true).open(&log).unwrap();
    f.set_len(committed - 10).unwrap();
    drop(f);
    let cut = fs::metadata(&log).unwrap().len();
    assert!(cut < len);
    assert!(matches!(Project::open(&root), Err(Error::Damaged(_))));
    assert_eq!(fs::metadata(&log).unwrap().len(), cut, "nothing truncated");
    assert!(!root.join("LOCK").exists(), "the lock is released");
    let v = verify(&root).unwrap();
    assert!(!v.ok());
    assert!(
        v.errors.iter().any(|e| e.contains("committed")),
        "{:?}",
        v.errors
    );
}

#[test]
fn interrupted_manifest_write_keeps_the_previous_manifest() {
    let t = TempDir::new("manifest");
    let root = t.join("p.dsr");
    let p = two_drive_project(&root);
    let gen = p.manifest().generation;
    let good = fs::read(root.join(MANIFEST)).unwrap();
    drop(p);
    let mut other: Value = serde_json::from_slice(&good).unwrap();
    other["generation"] = 9999.into();
    let other = serde_json::to_vec(&other).unwrap();
    for crash in [CrashPoint::MidTemp, CrashPoint::BeforeRename] {
        write_atomic_stage(&root.join(MANIFEST), &other, crash).unwrap();
        assert!(root.join("manifest.json.tmp").exists());
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), good);
        let ro = Project::open_read_only(&root).unwrap();
        assert_eq!(ro.manifest().generation, gen);
        let v = verify(&root).unwrap();
        assert!(v.ok(), "{:?}", v.errors);
        assert!(v.warnings.iter().any(|w| w.contains("manifest.json.tmp")));
        let p = Project::open(&root).unwrap();
        assert_eq!(p.manifest().generation, gen);
        assert!(p.notes().iter().any(|n| n.contains("interrupted manifest")));
        assert!(!root.join("manifest.json.tmp").exists());
    }
    // A completed write replaces it.
    write_atomic_stage(&root.join(MANIFEST), &other, CrashPoint::None).unwrap();
    assert_eq!(
        Project::open_read_only(&root)
            .unwrap()
            .manifest()
            .generation,
        9999
    );
}

#[test]
fn unknown_fields_and_extensions_survive() {
    let t = TempDir::new("compat");
    let root = t.join("p.dsr");
    drop(two_drive_project(&root));
    // A newer writer added fields everywhere.
    let mut m: Value = serde_json::from_slice(&fs::read(root.join(MANIFEST)).unwrap()).unwrap();
    m["future_top"] = serde_json::json!({"a": [1, 2, 3]});
    m["medium"]["future_medium"] = "x".into();
    m["drives"][0]["future_drive"] = 7.into();
    m["passes"][1]["future_pass"] = true.into();
    m["passes"][1]["settings"]["future_setting"] = 1.5.into();
    m["observations"][0]["checksums"]["future_sum"] = "y".into();
    fs::write(root.join(MANIFEST), serde_json::to_vec_pretty(&m).unwrap()).unwrap();

    // An older writer changes the project; the fields survive the rewrite.
    let mut p = Project::open(&root).unwrap();
    p.ensure_drive(&DriveInfo::identity("THIRD")).unwrap();
    p.merge(&MergeOptions::default()).unwrap();
    drop(p);
    let m2: Value = serde_json::from_slice(&fs::read(root.join(MANIFEST)).unwrap()).unwrap();
    assert_eq!(m2["future_top"], m["future_top"]);
    assert_eq!(m2["medium"]["future_medium"], "x");
    assert_eq!(m2["drives"][0]["future_drive"], 7);
    assert_eq!(m2["passes"][1]["future_pass"], true);
    assert_eq!(m2["passes"][1]["settings"]["future_setting"], 1.5);
    assert_eq!(m2["observations"][0]["checksums"]["future_sum"], "y");
    assert!(m2["generation"].as_u64() > m["generation"].as_u64());

    // A newer format version is refused.
    let mut newer = m2.clone();
    newer["format_version"] = 99.into();
    fs::write(root.join(MANIFEST), serde_json::to_vec(&newer).unwrap()).unwrap();
    assert!(matches!(Project::open(&root), Err(Error::Manifest(_))));
    // Paths must stay inside the project.
    let mut evil = m2.clone();
    evil["observations"][0]["path"] = "/dev/sda".into();
    fs::write(root.join(MANIFEST), serde_json::to_vec(&evil).unwrap()).unwrap();
    assert!(matches!(
        Project::open_read_only(&root),
        Err(Error::Manifest(_))
    ));
}

#[test]
fn imported_store_keeps_extensions_and_strips_grey_data() {
    let t = TempDir::new("ext");
    let src = t.join("src.dsm");
    let mut st = SampleStore::create(&src, 2048).unwrap();
    let mut recs = Vec::new();
    for (pass, drive) in [(1, "A"), (1, "B"), (2, "A")] {
        for l in 0..4 {
            let mut r = rec(l, pass, drive, Some(cooked(l)));
            r.meta.extensions = vec![
                Extension {
                    tag: 0x9001,
                    value: b"future".to_vec(),
                },
                Extension {
                    tag: ext::READ_DURATION_US,
                    value: 1500u32.to_le_bytes().to_vec(),
                },
            ];
            recs.push(r);
        }
    }
    st.append_records(&recs).unwrap();
    st.sync().unwrap();
    drop(st);
    let before = fs::read(&src).unwrap();

    for timing in [false, true] {
        let root = t.join(&format!("p{timing}.dsr"));
        let mut o = CreateOptions::new("dvd", 2048);
        o.options = Options {
            preserve_timing: timing,
            ..Options::default()
        };
        let mut p = Project::create(&root, &o).unwrap();
        let rep = p.import_store(&src).unwrap();
        assert_eq!(rep.records, 12);
        // Pass 1 of drive A and pass 1 of drive B get distinct ids.
        let ids: Vec<(u32, &str, u32)> = rep
            .passes
            .iter()
            .map(|x| (x.source_pass, x.drive.as_str(), x.pass))
            .collect();
        assert_eq!(ids, vec![(1, "A", 1), (1, "B", 2), (2, "A", 3)]);
        assert_eq!(rep.stripped_extensions, if timing { 0 } else { 12 });
        let r = p.records(2).unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].meta.extension(0x9001), Some(&b"future"[..]));
        assert_eq!(r[0].meta.extension(ext::READ_DURATION_US).is_some(), timing);
        assert_eq!(p.manifest().drives.len(), 2);
        assert_eq!(p.manifest().pass(2).unwrap().samples, 4);
        // Extra measurement files need the opt-in too.
        assert_eq!(
            p.add_extra("timing.csv", "timing", b"lba,us\n").is_ok(),
            timing
        );
        assert!(p.add_extra("sub.bin", "subchannel", &[0; 96]).is_err());
        drop(p);
        assert!(verify(&root).unwrap().ok());
    }
    assert_eq!(fs::read(&src).unwrap(), before, "the source is read-only");

    // A version-1 store imports too (records without timestamps).
    let v1 = t.join("v1.dsm");
    let mut st = SampleStore::create_with_version(&v1, 2048, 1).unwrap();
    st.append_batch(&[rec(9, 4, "OLD", Some(cooked(9))).sample])
        .unwrap();
    drop(st);
    let mut p = Project::create(&t.join("v1.dsr"), &CreateOptions::new("dvd", 2048)).unwrap();
    p.import_store(&v1).unwrap();
    assert_eq!(p.records(9).unwrap()[0].meta.time_us, 0);
    // Wrong sector size is refused.
    let raw = t.join("raw.dsm");
    drop(SampleStore::create(&raw, 2352).unwrap());
    assert!(matches!(p.import_store(&raw), Err(Error::Invalid(_))));
}

#[test]
fn image_and_mapfile_import() {
    let t = TempDir::new("img");
    let img = t.join("in.img");
    let mut bytes = Vec::new();
    for l in 0..10 {
        bytes.extend(cooked(l));
    }
    fs::write(&img, &bytes).unwrap();
    let blk = |pos: u64, size: u64, status| Block { pos, size, status };
    let map = Mapfile::from_blocks(
        CurrentStatus {
            pos: 0,
            phase: Phase::Finished,
            pass: None,
        },
        vec![
            blk(0, 4 * 2048, BlockStatus::Finished),
            blk(4 * 2048, 2048 + 100, BlockStatus::BadSector),
            blk(5 * 2048 + 100, 2048 - 100, BlockStatus::Finished),
            blk(6 * 2048, 2 * 2048, BlockStatus::NonTried),
            blk(8 * 2048, 2 * 2048, BlockStatus::Finished),
        ],
    )
    .unwrap();
    let mp = t.join("in.map");
    fs::write(&mp, map.to_canonical_string()).unwrap();
    let root = t.join("p.dsr");
    let mut p = Project::create(&root, &CreateOptions::new("dvd", 2048)).unwrap();
    let rep = p
        .import_image(
            &img,
            &mp,
            &ImageImport {
                first_lba: 100,
                drive: None,
            },
        )
        .unwrap();
    assert_eq!(
        (rep.data_sectors, rep.failed_sectors, rep.untried_sectors),
        (6, 2, 2)
    );
    assert_eq!(p.manifest().drives[0].identity, "image:in.img");
    let m = p.merge(&MergeOptions::default()).unwrap();
    assert_eq!((m.resolved.first_lba, m.resolved.end_lba), (100, 110));
    let out = t.join("out.img");
    p.export(
        ExportKind::Image,
        &ExportPaths {
            image: out.clone(),
            mapfile: t.join("out.map"),
        },
    )
    .unwrap();
    assert_eq!(
        map_statuses(&t.join("out.map"), 2048)
            .iter()
            .collect::<String>(),
        "++++--??++"
    );
    let o = fs::read(&out).unwrap();
    assert_eq!(&o[..4 * 2048], &bytes[..4 * 2048]);
    assert_eq!(&o[8 * 2048..], &bytes[8 * 2048..]);
}

#[test]
fn flipped_byte_in_an_observation_log_is_caught() {
    let t = TempDir::new("flip");
    let root = t.join("p.dsr");
    let p = two_drive_project(&root);
    let log = root.join(&p.manifest().observations[0].path);
    drop(p);
    let mut b = fs::read(&log).unwrap();
    b[5000] ^= 0x01;
    fs::write(&log, &b).unwrap();
    let v = verify(&root).unwrap();
    assert!(!v.ok());
    assert!(
        v.errors.iter().any(|e| e.contains("checksum mismatch")),
        "{:?}",
        v.errors
    );
    assert!(
        v.errors
            .iter()
            .any(|e| e.contains("damaged committed area")),
        "{:?}",
        v.errors
    );
    assert_eq!(v.logs[0].bad_chunks, vec![0]);
}

#[test]
fn stale_lock_is_taken_over_and_records_need_a_listed_pass() {
    let t = TempDir::new("lock");
    let root = t.join("p.dsr");
    drop(Project::create(&root, &CreateOptions::new("cd", 2352)).unwrap());
    fs::write(root.join("LOCK"), "999999999\n").unwrap();
    let mut p = Project::open(&root).unwrap();
    let r = Record {
        sample: ReadSample::failed(0, 77, SourceId::new("d", 0, "m"), None),
        meta: RecordMeta::default(),
    };
    assert!(matches!(p.add_records(vec![r]), Err(Error::Invalid(_))));
    assert!(matches!(
        p.merge(&MergeOptions::default()),
        Err(Error::Invalid(_))
    ));
    assert!(Project::create(&root, &CreateOptions::new("cd", 2352)).is_err());
}
