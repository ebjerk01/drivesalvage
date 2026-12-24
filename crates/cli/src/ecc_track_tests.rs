// SPDX-License-Identifier: GPL-3.0-or-later
//! Project repair of raw CD reads through track views. Generated data only:
//! ISO-like images with a primary volume descriptor, ECC data made by our own
//! `ecc augment` / `ecc create`, raw sectors by `drivesalvage-cdsector`, a
//! mixed-mode disc read by `optical read --mode raw` from an in-process virtual
//! drive with unreadable sectors.
//!
//! Provenance: our own tests.

#![allow(clippy::single_range_in_vec_init)]

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::synth::Rng;
use drivesalvage_cdsector::{build_sector, build_xa_sector, Mode, Msf, Subheader, SECTOR_SIZE};
use drivesalvage_dsr::{CreateOptions as DsrCreate, ImageImport, MergeOptions, Project};
use drivesalvage_merge::{CdCheck, CheckResult, SectorCheck};
use drivesalvage_vdrive::{
    in_process_shared, ConditionalSector, DriveConfig, DriveStateModel, MediaKind, Medium,
    SharedDrive, VirtualDrive,
};
use serde_json::Value;

use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn ps(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// An ISO-like image of `blocks` 2048-byte blocks: random data with a primary
/// volume descriptor at block 16 whose volume space size is `pvd_size`.
fn iso(blocks: usize, seed: u64, pvd_size: u32) -> Vec<u8> {
    let mut v = vec![0u8; blocks * 2048];
    Rng::new(seed).fill(&mut v);
    let pvd = &mut v[16 * 2048..17 * 2048];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    pvd[80..84].copy_from_slice(&pvd_size.to_le_bytes());
    pvd[84..88].copy_from_slice(&pvd_size.to_be_bytes());
    v
}

fn augment(t: &TempDir, iso: &[u8], capacity: u64, roots: Option<u16>) -> Vec<u8> {
    let ip = t.join("plain.iso");
    fs::write(&ip, iso).unwrap();
    let ap = t.join("aug.iso");
    let _ = fs::remove_file(&ap);
    let cap = capacity.to_string();
    let mut a = vec![
        "augment",
        ps(&ip),
        "-o",
        ps(&ap),
        "--capacity",
        &cap,
        "--progress",
        "none",
    ];
    let r = roots.map(|r| r.to_string());
    if let Some(r) = &r {
        a.extend(["--roots", r]);
    }
    let d = crate::ecc::run(&s(&a));
    assert_eq!(d.code, 0, "{}", d.err);
    fs::read(ap).unwrap()
}

/// Raw sectors of `data` (2048-byte blocks) from `first_lba`: Mode 1, or
/// Mode 2 Form 1 with plain data subheaders.
fn raw(data: &[u8], first_lba: i64, form1: bool) -> Vec<u8> {
    data.chunks(2048)
        .enumerate()
        .flat_map(|(i, b)| {
            let msf = Msf::from_lba((first_lba + i as i64) as i32).unwrap();
            if form1 {
                build_xa_sector(msf, Subheader::data(false), b, true).unwrap()
            } else {
                build_sector(Mode::Mode1, msf, b).unwrap()
            }
        })
        .collect()
}

/// A ddrescue mapfile over `sectors` sectors of `ss` bytes with `bad` unread.
fn mapfile(sectors: u64, ss: u64, bad: &[Range<u64>]) -> String {
    let mut lines = vec!["0x0 + 1".to_string()];
    let mut pos = 0u64;
    let mut push = |a: u64, b: u64, c: char| {
        if b > a {
            lines.push(format!("{:#x} {:#x} {c}", a * ss, (b - a) * ss));
        }
    };
    for r in bad {
        push(pos, r.start, '+');
        push(r.start, r.end, '-');
        pos = r.end;
    }
    push(pos, sectors, '+');
    lines.join("\n") + "\n"
}

/// A raw CD project (no layout: one data track) of `data` from LBA 0 with
/// the `bad` sectors unread, merged.
fn raw_project(t: &TempDir, name: &str, data: &[u8], bad: &[Range<u64>], form1: bool) -> PathBuf {
    let mut bin = raw(data, 0, form1);
    for r in bad {
        bin[r.start as usize * SECTOR_SIZE..r.end as usize * SECTOR_SIZE].fill(0);
    }
    let sectors = (data.len() / 2048) as u64;
    let bp = t.join(&format!("{name}.bin"));
    fs::write(&bp, &bin).unwrap();
    let mp = t.join(&format!("{name}.map"));
    fs::write(&mp, mapfile(sectors, SECTOR_SIZE as u64, bad)).unwrap();
    let dir = t.join(&format!("{name}.dsr"));
    let mut p = Project::create(&dir, &DsrCreate::new("cd", SECTOR_SIZE as u32)).unwrap();
    p.import_image(
        &bp,
        &mp,
        &ImageImport {
            first_lba: 0,
            drive: None,
        },
    )
    .unwrap();
    p.merge(&MergeOptions::default()).unwrap();
    dir
}

fn repair(dir: &Path, more: &[&str]) -> (crate::Done, Value) {
    let mut a = vec![
        "repair",
        "--project",
        ps(dir),
        "--progress",
        "none",
        "--json",
    ];
    a.extend_from_slice(more);
    let d = crate::ecc::run(&s(&a));
    let v = serde_json::from_str(&d.out).unwrap_or(Value::Null);
    (d, v)
}

fn resolved_image(dir: &Path) -> Vec<u8> {
    let p = Project::open_read_only(dir).unwrap();
    let r = p.manifest().resolved.clone().unwrap();
    fs::read(p.path_of(&r.file("image").unwrap().path).unwrap()).unwrap()
}

fn no_views_left(dir: &Path) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        assert!(!n.starts_with(super::VIEW_PREFIX), "left behind: {n}");
    }
}

fn drive(image: &Path, bad: &[Range<i64>]) -> SharedDrive {
    let cfg = DriveConfig {
        serial: "ECCRAW".into(),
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

/// The case found on a real disc, scaled down: session 1 has two audio
/// tracks, session 2 one Mode 1 track burned from an augmented ISO (its PVD
/// gives the absolute volume size, as a multi-session ISO does). Read raw
/// with unreadable sectors, merged, repaired as a project: the rebuilt
/// sectors pass EDC/ECC, the merge marks them, and the BIN/CUE export's data
/// track is the augmented ISO again.
#[test]
fn mixed_mode_cd_read_raw_is_repaired_as_a_project() {
    let t = TempDir::new("eccraw-mixed");
    const S2: i64 = 11_600; // 200 audio sectors + the 11 400-sector gap
    let plain = iso(300, 7, (S2 + 300) as u32);
    let aug = augment(&t, &plain, 500, None);
    let n = aug.len() / 2048;
    assert!(n > 300 && n <= 500);
    let mut audio = vec![0u8; 200 * SECTOR_SIZE];
    Rng::new(3).fill(&mut audio);
    fs::write(t.join("a.bin"), &audio).unwrap();
    fs::write(t.join("d.bin"), raw(&aug, S2, false)).unwrap();
    let cue = t.join("disc.cue");
    fs::write(
        &cue,
        "REM SESSION 01\nFILE \"a.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  \
         TRACK 02 AUDIO\n    INDEX 01 00:01:25\nREM SESSION 02\nFILE \"d.bin\" BINARY\n  \
         TRACK 03 MODE1/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let bad = [S2 + 40..S2 + 52, S2 + 210..S2 + 213];
    let mut dev = in_process_shared(&drive(&cue, &bad));
    let dir = t.join("disc.dsr");
    let p = ps(&dir);
    let Some(crate::optical::OpticalCmd::Read(a)) = crate::optical::parse(&s(&[
        "read",
        "/dev/vd",
        "--project",
        p,
        "--mode",
        "raw",
        "--no-c2",
        "--json",
    ]))
    .unwrap() else {
        panic!("not a read")
    };
    let d = crate::optical::read_with(&mut dev, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    let m = crate::dsr::run(&s(&["merge", p]));
    assert_eq!(m.code, 0, "{}", m.err);
    let gen0 = Project::open_read_only(&dir)
        .unwrap()
        .manifest()
        .resolved
        .clone()
        .unwrap()
        .generation;

    // Naming an audio track or a missing one is refused.
    let (d, _) = repair(&dir, &["--track", "1"]);
    assert_eq!(d.code, 1);
    assert!(d.err.contains("audio track"), "{}", d.err);
    let (d, _) = repair(&dir, &["--track", "9"]);
    assert!(
        d.err.contains("no track 9") && d.err.contains("1-3"),
        "{}",
        d.err
    );

    let (d, v) = repair(&dir, &[]);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    let r = &v["result"];
    assert_eq!(r["repair"]["repaired_blocks"], 15, "{r}");
    assert_eq!(r["repair"]["digest_ok"], true);
    assert_eq!(r["project"]["derived"]["recovered"], 15);
    assert_eq!(r["project"]["track"]["track"], 3);
    assert_eq!(r["project"]["track"]["first_lba"], S2);
    assert_eq!(r["project"]["track"]["unreadable"], 15);
    assert!(
        !r["repair"]["before"]["image"]
            .as_str()
            .unwrap()
            .contains(super::VIEW_PREFIX),
        "{r}"
    );
    no_views_left(&dir);

    // The new resolution: every data sector verifies, the rebuilt ones marked.
    let pr = Project::open_read_only(&dir).unwrap();
    let res = pr.manifest().resolved.clone().unwrap();
    assert!(res.generation > gen0);
    assert_eq!(res.summary["ecc_recovered"], 15);
    let img = resolved_image(&dir);
    let check = CdCheck::new();
    for i in 0..n as i64 {
        let lba = S2 + i;
        let off = (lba - res.first_lba) as usize * SECTOR_SIZE;
        let sec = &img[off..off + SECTOR_SIZE];
        assert_eq!(check.check(lba, sec), CheckResult::Valid, "LBA {lba}");
        assert_eq!(
            &sec[16..2064],
            &aug[i as usize * 2048..(i as usize + 1) * 2048]
        );
    }
    let report =
        fs::read_to_string(pr.path_of(&res.file("report").unwrap().path).unwrap()).unwrap();
    let marked = report
        .lines()
        .filter(|l| l.contains("\"ecc_recovered\":true"))
        .count();
    assert_eq!(marked, 15);
    let vr = drivesalvage_dsr::verify(&dir).unwrap();
    assert!(vr.errors.is_empty(), "{:?}", vr.errors);
    drop(pr);

    // The BIN/CUE export: audio tracks, then the data track = the ISO.
    let out = t.join("out/disc.cue");
    let e = crate::dsr::run(&s(&["export", p, "--format", "cue", "-o", ps(&out)]));
    assert_eq!(e.code, 0, "{}", e.err);
    let bin = fs::read(out.with_extension("bin")).unwrap();
    assert_eq!(bin.len(), (200 + n) * SECTOR_SIZE);
    let track: Vec<u8> = bin[200 * SECTOR_SIZE..]
        .chunks(SECTOR_SIZE)
        .flat_map(|c| c[16..2064].to_vec())
        .collect();
    assert_eq!(track, aug);

    // Again: nothing to do, nothing added.
    let (d, v) = repair(&dir, &[]);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    assert_eq!(v["result"]["repair"]["status"], "nothing-to-do");
    assert!(v["result"]["project"].get("derived").is_none());
    // Human output names the track.
    let d = crate::ecc::run(&s(&["repair", "--project", p, "--progress", "none"]));
    assert!(
        d.out.contains("data track:") && d.out.contains("session 2"),
        "{}",
        d.out
    );
}

/// A data-only CD read raw (no layout): augmented ISO, and a plain ISO with a
/// sidecar ECC file of 2048-byte blocks; Mode 1 and Mode 2 Form 1.
#[test]
fn data_only_raw_cd_projects_with_augmented_and_sidecar_ecc() {
    let t = TempDir::new("eccraw-data");
    let plain = iso(400, 11, 400);
    let aug = augment(&t, &plain, 700, None);
    for form1 in [false, true] {
        let name = if form1 { "aug-xa" } else { "aug" };
        let dir = raw_project(&t, name, &aug, &[100..130, 395..397], form1);
        let (d, v) = repair(&dir, &[]);
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        let r = &v["result"];
        assert_eq!(r["project"]["derived"]["recovered"], 32, "{r}");
        assert_eq!(
            r["project"]["track"]["mode"],
            if form1 { "mode2-form1" } else { "mode1" }
        );
        assert_eq!(resolved_image(&dir), raw(&aug, 0, form1), "{name}");
        no_views_left(&dir);
    }
    // Sidecar made from the plain ISO.
    let ip = t.join("plain.iso");
    fs::write(&ip, &plain).unwrap();
    let ep = t.join("plain.ecc");
    let d = crate::ecc::run(&s(&[
        "create",
        ps(&ip),
        "-o",
        ps(&ep),
        "--progress",
        "none",
    ]));
    assert_eq!(d.code, 0, "{}", d.err);
    let dir = raw_project(&t, "side", &plain, &[5..9, 200..215], false);
    let (d, v) = repair(&dir, &["--ecc", ps(&ep)]);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    assert_eq!(v["result"]["project"]["derived"]["recovered"], 19);
    assert_eq!(resolved_image(&dir), raw(&plain, 0, false));
    // --track on a project without that track.
    let (d, _) = repair(&dir, &["--ecc", ps(&ep), "--track", "2"]);
    assert!(d.err.contains("no track 2"), "{}", d.err);
    // dvdisaster RS02 inside the data track.
    let rp = t.join("rs02.iso");
    let d = crate::ecc::run(&s(&[
        "augment",
        ps(&ip),
        "--method",
        "rs02",
        "--capacity",
        "700",
        "-o",
        ps(&rp),
        "--progress",
        "none",
    ]));
    assert_eq!(d.code, 0, "{}", d.err);
    let rs = fs::read(&rp).unwrap();
    let dir = raw_project(&t, "rs02", &rs, &[50..70], false);
    let (d, v) = repair(&dir, &[]);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    assert_eq!(v["result"]["repair"]["repaired"], 20, "{v}");
    assert_eq!(v["result"]["project"]["derived"]["recovered"], 20);
    assert_eq!(resolved_image(&dir), raw(&rs, 0, false));
    no_views_left(&dir);
}

/// A rebuilt Form 1 sector takes the subheader both neighbours agree on, and
/// none when they differ or one side has none.
#[test]
fn form1_subheader_from_agreeing_neighbours() {
    use super::{Kind, Subheaders, TrackView, ViewInfo};
    let a = Subheader::data(false);
    let mut b = a;
    b.submode |= 0x81; // EOR + EOF
    let view = TrackView {
        info: ViewInfo {
            track: 1,
            session: 1,
            first_lba: 0,
            end_lba: 7,
            block_size: 2048,
            mode: "mode2-form1",
            sectors: 7,
            unreadable: 4,
        },
        path: PathBuf::from("/nonexistent/view"),
        map: None,
        kinds: vec![
            Kind::Bad,
            Kind::Form1(a),
            Kind::Bad,
            Kind::Form1(a),
            Kind::Bad,
            Kind::Form1(b),
            Kind::Bad,
        ],
    };
    let subs = Subheaders::of(&view);
    let got: Vec<Option<Subheader>> = (0..7).map(|i| subs.at(i)).collect();
    assert_eq!(got, vec![None, None, Some(a), None, None, None, None]);
    let blk = vec![7u8; 2048];
    let s2 = view.sector(2, &blk, &subs).unwrap().unwrap();
    assert_eq!(CdCheck::new().check(2, &s2), CheckResult::Valid);
    assert_eq!(view.sector(4, &blk, &subs).unwrap(), None);
    assert_eq!(view.sector(9, &blk, &subs).unwrap(), None);
}

/// More damage in a row than the ECC data can repair: an honest report with
/// the row counts, exit 1, and the project untouched.
#[test]
fn over_the_limit_is_reported_and_nothing_is_written() {
    let t = TempDir::new("eccraw-over");
    let plain = iso(300, 13, 300);
    let aug = augment(&t, &plain, 330, Some(8));
    let dir = raw_project(&t, "over", &aug, &[20..60], false);
    let before = fs::read_to_string(dir.join("manifest.json")).unwrap();
    let (d, v) = repair(&dir, &[]);
    assert_eq!(d.code, 1, "{}{}", d.out, d.err);
    let r = &v["result"]["repair"];
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["repaired_blocks"], 0);
    assert_eq!(r["unrepaired_blocks"], 40);
    assert!(r["before"]["worst_row_erasures"].as_u64().unwrap() > 8);
    assert!(r["before"]["unrepairable_rows"].as_u64().unwrap() > 0);
    assert!(v["result"]["project"].get("derived").is_none());
    assert_eq!(
        fs::read_to_string(dir.join("manifest.json")).unwrap(),
        before
    );
    no_views_left(&dir);
    let d = crate::ecc::run(&s(&["repair", "--project", ps(&dir), "--progress", "none"]));
    assert_eq!(d.code, 1);
    assert!(
        d.out.contains("worst") && d.out.contains("NOT repairable"),
        "{}",
        d.out
    );
}

/// No ECC data: the message says where it looked and suggests --scan.
#[test]
fn no_ecc_says_where_it_looked() {
    let t = TempDir::new("eccraw-none");
    let plain = iso(200, 17, 200);
    let dir = raw_project(&t, "none", &plain, &[190..200], false);
    let (d, _) = repair(&dir, &[]);
    assert_eq!(d.code, 1);
    assert!(
        d.err.contains("data track 1")
            && d.err.contains("2048-byte user data")
            && d.err.contains("10 of 200 sectors unreadable")
            && d.err.contains("unreadable area; try --scan"),
        "{}",
        d.err
    );
    let (d, _) = repair(&dir, &["--scan"]);
    assert!(d.err.contains("search of every sector"), "{}", d.err);
    no_views_left(&dir);
    // A 2048-byte (DVD) project: unchanged path, a better message.
    let ip = t.join("none.iso");
    fs::write(&ip, &plain).unwrap();
    let mp = t.join("none2048.map");
    fs::write(&mp, mapfile(200, 2048, &[])).unwrap();
    let dvd = t.join("dvd.dsr");
    let mut p = Project::create(&dvd, &DsrCreate::new("dvd", 2048)).unwrap();
    p.import_image(
        &ip,
        &mp,
        &ImageImport {
            first_lba: 0,
            drive: None,
        },
    )
    .unwrap();
    p.merge(&MergeOptions::default()).unwrap();
    drop(p);
    let (d, _) = repair(&dvd, &[]);
    assert_eq!(d.code, 1);
    assert!(
        d.err.contains("resolved image (2048-byte sectors") && d.err.contains("--scan"),
        "{}",
        d.err
    );
    let (d, _) = repair(&dvd, &["--track", "1"]);
    assert!(d.err.contains("raw 2352-byte CD sectors"), "{}", d.err);
}

#[test]
fn parses_track() {
    use crate::ecc::{parse, EccCmd};
    let (c, _) = parse(&s(&["repair", "--project", "d.dsr", "--track", "11"]))
        .unwrap()
        .unwrap();
    assert!(matches!(
        c,
        EccCmd::RepairProject {
            track: Some(11),
            ..
        }
    ));
    assert!(parse(&s(&["repair", "--project", "d", "--track", "0"])).is_err());
    assert!(parse(&s(&["repair", "a.iso", "-o", "b", "--track", "2"])).is_err());
    assert!(parse(&s(&["verify", "a.iso", "--track", "2"])).is_err());
    let (c, _) = crate::ecc::parse_dsr_repair(&s(&["d.dsr", "--track", "3"]))
        .unwrap()
        .unwrap();
    assert!(matches!(c, EccCmd::RepairProject { track: Some(3), .. }));
}
