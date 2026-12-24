// SPDX-License-Identifier: GPL-3.0-or-later
//! Multi-drive recovery and the CD exports of a project, against in-process
//! virtual drives with different damage. Generated data only.
//!
//! Provenance: our own tests; generated data only.

#![allow(clippy::single_range_in_vec_init)]

use std::cell::RefCell;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::Mode as CdMode;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_vdrive::{
    in_process_shared, ConditionalSector, DriveConfig, DriveStateModel, MediaKind, Medium,
    SharedDrive, VirtualDrive,
};
use serde_json::Value;

use super::recover::{parse as parse_recover, recover_with, DriveSlot};
use super::*;
use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn disc(dir: &TempDir, n: i32) -> PathBuf {
    let mut rng = Rng::new(21);
    let bin: Vec<u8> = (0..n)
        .flat_map(|l| random_sector(&mut rng, CdMode::Mode1, l))
        .collect();
    fs::write(dir.join("disc.bin"), bin).unwrap();
    let c = dir.join("disc.cue");
    fs::write(
        &c,
        "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    c
}

fn drive(image: &Path, serial: &str, bad: &[Range<i64>]) -> SharedDrive {
    let cfg = DriveConfig {
        serial: serial.into(),
        drive_state: DriveStateModel {
            conditional: bad
                .iter()
                .map(|r| ConditionalSector {
                    lbas: r.clone(),
                    max_speed_kbps: Some(1),
                    min_retry_count: None,
                })
                .collect(),
            ..DriveStateModel::default()
        },
        ..DriveConfig::default()
    };
    SharedDrive::new(VirtualDrive::with_medium(
        cfg,
        Medium::open(image, Some(MediaKind::CdRom)).unwrap(),
    ))
}

/// Records the LBAs of every READ CD.
struct Lbas(SharedDrive, Rc<RefCell<Vec<i64>>>);

impl MmcDevice for Lbas {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        if cdb[0] == 0xbe {
            let l = i64::from(i32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
            let n = (i64::from(cdb[6]) << 16) | (i64::from(cdb[7]) << 8) | i64::from(cdb[8]);
            self.1.borrow_mut().extend(l..l + n);
        }
        self.0.execute(cdb, buf)
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.0.execute_out(cdb, data)
    }
}

#[test]
fn three_drives_recover_what_one_cannot() {
    let dir = TempDir::new("recover3");
    let c = disc(&dir, 200);
    let project = dir.join("p.dsr");
    let a = parse_recover(&s(&[
        "--project",
        project.to_str().unwrap(),
        "--drive",
        "/dev/vda",
        "--drive",
        "/dev/vdb",
        "--drive",
        "/dev/vdc",
        "--drive",
        "/dev/vdd",
        "--passes",
        "2",
        "--mode",
        "raw",
        "--no-c2",
        "--json",
    ]))
    .unwrap()
    .unwrap();
    // A: two bad areas. B: shares 45..48 with A. C: shares 46 only. D: unused.
    let b_lbas: Rc<RefCell<Vec<i64>>> = Rc::default();
    let mut ta = in_process_shared(&drive(&c, "VDA", &[40..50, 120..125]));
    let mut tb =
        MockTransport::new().with_mmc(Lbas(drive(&c, "VDB", &[45..48, 150..152]), b_lbas.clone()));
    let mut tc = in_process_shared(&drive(&c, "VDC", &[46..47]));
    let mut td = in_process_shared(&drive(&c, "VDD", &[]));
    let mut slots = vec![
        DriveSlot {
            device: "/dev/vda".into(),
            dev: &mut ta,
            max_transfer: Some(65_536),
        },
        DriveSlot {
            device: "/dev/vdb".into(),
            dev: &mut tb,
            max_transfer: Some(65_536),
        },
        DriveSlot {
            device: "/dev/vdc".into(),
            dev: &mut tc,
            max_transfer: Some(65_536),
        },
        DriveSlot {
            device: "/dev/vdd".into(),
            dev: &mut td,
            max_transfer: Some(65_536),
        },
    ];
    let mut seen = [0u32; 4];
    let d = recover_with(
        &mut slots,
        &a,
        &|| false,
        &mut |i, _| seen[i] += 1,
        &mut NoMap,
    );
    assert_eq!(d.code, 0, "{}\n{}", d.err, d.out);
    let v: Value = serde_json::from_str(&d.out).unwrap();
    let r = &v["result"];
    let t = r["turns"].as_array().unwrap();
    assert_eq!(t[0]["role"], "fast");
    assert_eq!(t[0]["recovered_after"], 185, "{r}");
    assert_eq!(t[1]["role"], "retry");
    assert_eq!(t[1]["given"], serde_json::json!([[40, 50], [120, 125]]));
    assert_eq!(t[1]["recovered_after"], 197);
    assert_eq!(t[2]["given"], serde_json::json!([[45, 48]]));
    assert_eq!(t[2]["recovered_after"], 199);
    assert_eq!(t[3]["given"], serde_json::json!([[46, 47]]));
    assert_eq!(t[3]["recovered_after"], 200);
    assert_eq!(r["recovered"], 200);
    assert_eq!(r["bad_ranges"], serde_json::json!([]));
    // B read only the ranges it was given.
    let given: Vec<i64> = (40..50).chain(120..125).collect();
    let b = b_lbas.borrow();
    assert!(!b.is_empty());
    assert!(b.iter().all(|l| given.contains(l)), "{b:?}");
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
    // Contributions: sectors only one drive returned data for.
    let drives = r["drives"].as_array().unwrap();
    assert_eq!(drives.len(), 4);
    let sole = |serial: &str| {
        drives
            .iter()
            .find(|d| d["drive"].as_str().unwrap().contains(serial))
            .unwrap()["sole_sectors"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(sole("VDA"), 185);
    assert_eq!(sole("VDB"), 12);
    assert_eq!(sole("VDC"), 2);
    assert_eq!(sole("VDD"), 1);

    // dsr merge reports the drives too.
    let m = crate::dsr::run(&s(&["merge", project.to_str().unwrap(), "--json"]));
    assert_eq!(m.code, 0, "{}", m.err);
    let mv: Value = serde_json::from_str(&m.out).unwrap();
    assert_eq!(mv["result"]["drives"].as_array().unwrap().len(), 4);
}

#[test]
fn recover_refuses_bad_options_before_reading() {
    assert!(parse_recover(&s(&["--drive", "/dev/a"])).is_err());
    assert!(parse_recover(&s(&["--project", "p"])).is_err());
    assert!(parse_recover(&s(&["--project", "p", "--drive", "a", "--drive", "a"])).is_err());
    assert!(parse_recover(&s(&["--project", "p", "--drive", "a", "--mode", "x"])).is_err());
    assert!(parse_recover(&s(&["--project", "p", "--drive", "a", "--bogus"])).is_err());
    let ok = parse_recover(&s(&["--project", "p", "--drive", "a", "--fua-retries"]))
        .unwrap()
        .unwrap();
    assert_eq!(ok.read_opts, s(&["--fua-retries"]));
}

/// A two-session CD: session 1 LBA 0..100, session 2 from 11 500 (the
/// standard 11 400-sector gap).
fn two_sessions(dir: &TempDir) -> PathBuf {
    let mut rng = Rng::new(31);
    let s1: Vec<u8> = (0..100)
        .flat_map(|l| random_sector(&mut rng, CdMode::Mode1, l))
        .collect();
    let s2: Vec<u8> = (11_500..11_560)
        .flat_map(|l| random_sector(&mut rng, CdMode::Mode1, l))
        .collect();
    fs::write(dir.join("s1.bin"), s1).unwrap();
    fs::write(dir.join("s2.bin"), s2).unwrap();
    let c = dir.join("two.cue");
    fs::write(
        &c,
        "REM SESSION 01\nFILE \"s1.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n\
         REM SESSION 02\nFILE \"s2.bin\" BINARY\n  TRACK 02 MODE1/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    c
}

#[test]
fn two_session_cd_exports_as_multisession_cue_and_clonecd() {
    let dir = TempDir::new("ms-export");
    let c = two_sessions(&dir);
    let project = dir.join("p.dsr");
    let mut t = in_process_shared(&drive(&c, "VDM", &[]));
    let Some(OpticalCmd::Read(a)) = parse(&s(&[
        "read",
        "/dev/vd",
        "--project",
        project.to_str().unwrap(),
        "--mode",
        "raw",
        "--no-c2",
        "--json",
    ]))
    .unwrap() else {
        panic!()
    };
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}", d.err);
    let r: Value = serde_json::from_str(&d.out).unwrap();
    // The gap between the sessions is not readable: wrong mode, not damage.
    assert_eq!(
        r["result"]["wrong_mode_ranges"],
        serde_json::json!([[100, 11500]])
    );
    assert_eq!(r["result"]["unrecovered"], 0);
    let p = project.to_str().unwrap();
    let m = crate::dsr::run(&s(&["merge", p]));
    assert_eq!(m.code, 0, "{}", m.err);

    let cue = dir.join("out.cue");
    let e = crate::dsr::run(&s(&[
        "export",
        p,
        "--format",
        "cue",
        "-o",
        cue.to_str().unwrap(),
    ]));
    assert_eq!(e.code, 0, "{}", e.err);
    let text = fs::read_to_string(&cue).unwrap();
    assert!(text.contains("REM SESSION 02"), "{text}");
    assert_eq!(fs::metadata(dir.join("out.bin")).unwrap().len(), 160 * 2352);
    let l = drivesalvage_formats::open(&cue).unwrap().layout;
    assert_eq!(
        l.tracks
            .iter()
            .map(|t| (t.session, t.first))
            .collect::<Vec<_>>(),
        vec![(1, 0), (2, 11_500)]
    );
    // The same sectors as the disc.
    let orig = fs::read(dir.join("s2.bin")).unwrap();
    let bin = fs::read(dir.join("out.bin")).unwrap();
    assert_eq!(&bin[100 * 2352..], &orig[..]);

    let ccd = dir.join("out.ccd");
    let e = crate::dsr::run(&s(&[
        "export",
        p,
        "--format",
        "ccd",
        "-o",
        ccd.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(e.code, 0, "{}", e.err);
    let ev: Value = serde_json::from_str(&e.out).unwrap();
    assert_eq!(ev["result"]["sectors"], 11_560);
    let text = fs::read_to_string(&ccd).unwrap();
    assert!(text.contains("Sessions=2"), "{text}");
    assert_eq!(
        fs::metadata(dir.join("out.img")).unwrap().len(),
        11_560 * 2352
    );
    let l = drivesalvage_formats::open(&ccd).unwrap().layout;
    assert_eq!(
        l.tracks
            .iter()
            .map(|t| (t.session, t.first))
            .collect::<Vec<_>>(),
        vec![(1, 0), (2, 11_500)]
    );
    assert_eq!(l.sessions.len(), 2);
    // Outputs are never overwritten.
    let again = crate::dsr::run(&s(&[
        "export",
        p,
        "--format",
        "ccd",
        "-o",
        ccd.to_str().unwrap(),
    ]));
    assert_ne!(again.code, 0);
}

/// The shape of a two-session Picture CD (mode 2 tracks, session 2 after the
/// standard gap), scaled down: session 1 LBA 0..100, session 2 11 500..11 560.
fn two_mode2_sessions(dir: &TempDir) -> PathBuf {
    let mut rng = Rng::new(41);
    let s1: Vec<u8> = (0..100)
        .flat_map(|l| random_sector(&mut rng, CdMode::Mode2Form1, l))
        .collect();
    let s2: Vec<u8> = (11_500..11_560)
        .flat_map(|l| random_sector(&mut rng, CdMode::Mode2Form1, l))
        .collect();
    fs::write(dir.join("m1.bin"), s1).unwrap();
    fs::write(dir.join("m2.bin"), s2).unwrap();
    let c = dir.join("pcd.cue");
    fs::write(
        &c,
        "REM SESSION 01\nFILE \"m1.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n\
         REM SESSION 02\nFILE \"m2.bin\" BINARY\n  TRACK 02 MODE2/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    c
}

/// Projects recorded before session lead-outs were kept end session 1's last
/// track where session 2 starts. The BIN/CUE export ends it at the true
/// lead-out (from the raw TOC, or else the standard gap), and the project
/// mounts as a two-session disc through the vhba loader.
#[test]
fn old_multisession_project_exports_and_mounts() {
    let dir = TempDir::new("ms-old");
    let c = two_mode2_sessions(&dir);
    let project = dir.join("pcd.dsr");
    let mut t = in_process_shared(&drive(&c, "VDP", &[]));
    let Some(OpticalCmd::Read(a)) = parse(&s(&[
        "read",
        "/dev/vd",
        "--project",
        project.to_str().unwrap(),
        "--mode",
        "raw",
        "--no-c2",
    ]))
    .unwrap() else {
        panic!()
    };
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}", d.err);
    drop(t);
    let p = project.to_str().unwrap();
    let m = crate::dsr::run(&s(&["merge", p]));
    assert_eq!(m.code, 0, "{}", m.err);

    // A new project ends session 1 at its lead-out.
    {
        let pr = drivesalvage_dsr::Project::open(&project).unwrap();
        let l = pr.manifest().layout.as_ref().unwrap();
        assert_eq!(l.tracks[0].end, 100, "{:?}", l.tracks);
    }
    // Make it look like an old project: session 1 runs on to 11 500.
    let set_old = |keep_raw: bool| {
        let mut pr = drivesalvage_dsr::Project::open(&project).unwrap();
        let mut l = pr.manifest().layout.clone().unwrap();
        l.tracks[0].end = 11_500;
        l.sessions[0].leadout = Some(11_500);
        if !keep_raw {
            l.raw = None;
        }
        pr.set_layout(Some(l));
        pr.commit().unwrap();
    };
    let export = |name: &str| {
        let cue = dir.join(name);
        let e = crate::dsr::run(&s(&[
            "export",
            p,
            "--format",
            "cue",
            "-o",
            cue.to_str().unwrap(),
        ]));
        assert_eq!(e.code, 0, "{}", e.err);
        let l = drivesalvage_formats::open(&cue).unwrap().layout;
        let tracks: Vec<_> = l
            .tracks
            .iter()
            .map(|t| (t.session, t.mode, t.first, t.end))
            .collect();
        assert_eq!(
            tracks,
            vec![
                (1, drivesalvage_formats::TrackMode::Mode2, 0, 100),
                (2, drivesalvage_formats::TrackMode::Mode2, 11_500, 11_560)
            ]
        );
        assert_eq!(
            fs::metadata(cue.with_extension("bin")).unwrap().len(),
            160 * 2352
        );
    };
    set_old(true);
    export("raw-toc.cue");
    set_old(false);
    export("inferred.cue");

    // `vdrive mount P.dsr` serves the project through this loader.
    let mut spec = drivesalvage_vhba::medium::DriveSpec::new(&project);
    spec.media = Some("cd".into());
    let loaded = drivesalvage_vhba::medium::open_with_cache(&spec, &dir.join("cache")).unwrap();
    let l = loaded.medium.layout();
    assert_eq!(l.sessions.len(), 2, "{:?}", loaded.notes);
    assert_eq!(l.sessions[0].leadout, 100);
    assert_eq!(
        l.tracks.iter().map(|t| t.first).collect::<Vec<_>>(),
        vec![0, 11_500]
    );
}

/// Live (`DS_VHBA_LIVE=1`, a DSTEST vhba drive): `vdrive mount P.dsr` of a
/// two-session project, read back through the kernel's SCSI path into a new
/// project with the same sessions and data.
#[cfg(target_os = "linux")]
#[test]
fn multisession_project_mounts_as_a_live_drive() {
    if !drivesalvage_vhba::harness::live_enabled() {
        eprintln!("skipped: set DS_VHBA_LIVE=1 (docs/VTEST.md)");
        return;
    }
    let dir = TempDir::new("ms-live");
    let c = two_mode2_sessions(&dir);
    let project = dir.join("src.dsr");
    let mut t = in_process_shared(&drive(&c, "VDL", &[]));
    let read_args = |dev: &str, p: &Path| {
        let Some(OpticalCmd::Read(a)) = parse(&s(&[
            "read",
            dev,
            "--project",
            p.to_str().unwrap(),
            "--mode",
            "raw",
            "--no-c2",
            "--json",
        ]))
        .unwrap() else {
            panic!()
        };
        a
    };
    let d = read_with(
        &mut t,
        &read_args("/dev/vd", &project),
        Some(65_536),
        &|| false,
        &mut |_| {},
    );
    assert_eq!(d.code, 0, "{}", d.err);
    drop(t);
    let m = crate::dsr::run(&s(&["merge", project.to_str().unwrap()]));
    assert_eq!(m.code, 0, "{}", m.err);

    let drive = drivesalvage_vhba::harness::live_drive(&project, None)
        .unwrap()
        .expect("live tests are on");
    let sg = drive.nodes.generic.clone().expect("an sg node");
    let mut dev = open_device(&sg, 30).unwrap();
    let copy = dir.join("copy.dsr");
    let a = read_args(sg.to_str().unwrap(), &copy);
    let max = dev.max_transfer_bytes();
    let d = read_with(&mut dev, &a, max, &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}", d.err);
    let r: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(r["result"]["unrecovered"], 0, "{r}");
    drop(dev);
    drop(drive);
    let pr = drivesalvage_dsr::Project::open(&copy).unwrap();
    let l = pr.manifest().layout.clone().unwrap();
    assert_eq!(
        l.tracks
            .iter()
            .map(|t| (t.session, t.start, t.end))
            .collect::<Vec<_>>(),
        vec![(1, 0, 100), (2, 11_500, 11_560)]
    );
}

/// An Enhanced CD (audio session with a catalog number, ISRC and CD-TEXT,
/// then a data session) read into a project: the audio is confirmed by
/// agreeing reads, the exports carry the disc's codes and text into a folder
/// that does not exist yet, and `disc files` looks for volume descriptors in
/// the data session only.
#[test]
fn enhanced_cd_project_keeps_codes_and_text() {
    use drivesalvage_vdrive::audio::{AudioCdSpec, AudioDrive};
    let dir = TempDir::new("ecd-codes");
    let mut spec = AudioCdSpec::simple(2, 120, 5);
    spec.catalog = Some("1234567890123".into());
    spec.title = Some("Album".into());
    spec.performer = Some("Band".into());
    spec.tracks[0].isrc = Some("GBAYE0000351".into());
    spec.tracks[0].title = Some("One".into());
    spec.data_session = Some(60);
    let mut t = MockTransport::new().with_mmc(AudioDrive::with_medium(spec.medium().unwrap()));
    let project = dir.join("e.dsr");
    let p = project.to_str().unwrap();
    let Some(OpticalCmd::Read(a)) = parse(&s(&[
        "read",
        "/dev/vd",
        "--project",
        p,
        "--mode",
        "raw",
        "--passes",
        "2",
        "--json",
    ]))
    .unwrap() else {
        panic!()
    };
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}", d.err);
    let m = crate::dsr::run(&s(&["merge", p, "--json"]));
    assert_eq!(m.code, 0, "{}", m.err);
    let mv: Value = serde_json::from_str(&m.out).unwrap();
    let sum = &mv["result"]["summary"];
    assert!(sum["agreed"].as_u64().unwrap() > 300, "{sum}");
    assert_eq!(sum["best_guess"], 0, "{sum}");

    let cue = dir.join("new/folder/e.cue");
    let e = crate::dsr::run(&s(&[
        "export",
        p,
        "--format",
        "cue",
        "-o",
        cue.to_str().unwrap(),
    ]));
    assert_eq!(e.code, 0, "{}", e.err);
    let text = fs::read_to_string(&cue).unwrap();
    for want in [
        "CATALOG 1234567890123",
        "TITLE \"Album\"",
        "PERFORMER \"Band\"",
        "TITLE \"One\"",
        "ISRC GBAYE0000351",
        "REM SESSION 02",
    ] {
        assert!(text.contains(want), "missing {want:?} in\n{text}");
    }
    let ccd = dir.join("ccd/e.ccd");
    let e = crate::dsr::run(&s(&[
        "export",
        p,
        "--format",
        "ccd",
        "-o",
        ccd.to_str().unwrap(),
    ]));
    assert_eq!(e.code, 0, "{}", e.err);
    let text = fs::read_to_string(&ccd).unwrap();
    for want in ["CATALOG=1234567890123", "[CDText]", "ISRC=GBAYE0000351"] {
        assert!(text.contains(want), "missing {want:?} in\n{text}");
    }

    // No volume descriptor search in the audio session: neither for the
    // disc (the last session is listed) nor for session 1 itself.
    for extra in [&[][..], &["--session", "1"][..]] {
        let mut args = s(&["files", cue.to_str().unwrap(), "--json"]);
        args.extend(s(extra));
        let f = crate::disc::run(&args);
        assert!(
            !f.out.contains("volume recognition sector unreadable"),
            "{extra:?}: {}",
            f.out
        );
    }
}
