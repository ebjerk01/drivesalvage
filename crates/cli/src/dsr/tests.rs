// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests of `dsr` and `optical read --project` against the simulated
//! drive. Generated data only.
//!
//! Provenance: our own tests; generated data only.

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::{BitOrder, SECTOR_SIZE};
use drivesalvage_image::Mapfile;
use drivesalvage_transport::mock::MockTransport;
use serde_json::Value;

use super::*;
use crate::optical::sim::{Damage, Disc, SimDrive};
use crate::optical::{merge, read_with, MergeArgs, ModeArg};
use crate::testutil::TempDir;

#[test]
fn a_session_ends_at_its_own_leadout() {
    use drivesalvage_core::mmc::RawSession;
    let track = |number, session, start, end| LayoutTrack {
        number,
        session,
        mode: "mode2".into(),
        control: Some(4),
        start,
        end,
        extra: Map::new(),
    };
    let session = |number, track, lead_out| RawSession {
        number,
        first_track: Some(track),
        last_track: Some(track),
        disc_type: Some(0x20),
        lead_out_lba: lead_out,
    };
    // A two-session Kodak Picture CD as a BW-16D1HT reported it.
    let mut t = vec![track(1, 1, 0, 199_067), track(2, 2, 199_067, 206_417)];
    end_sessions_at_leadout(
        &mut t,
        &[session(1, 1, Some(187_667)), session(2, 2, Some(206_417))],
    );
    assert_eq!((t[0].start, t[0].end), (0, 187_667));
    assert_eq!((t[1].start, t[1].end), (199_067, 206_417));
    // A lead-out outside the track, or none, changes nothing.
    end_sessions_at_leadout(&mut t, &[session(1, 1, Some(300_000)), session(2, 2, None)]);
    assert_eq!(t[0].end, 187_667);
    assert_eq!(t[1].end, 206_417);
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn read_args(device_store: &Path, project: Option<&Path>, passes: u32) -> ReadArgs {
    ReadArgs {
        device: PathBuf::from("/dev/sr0"),
        store: device_store.to_path_buf(),
        project: project.map(Path::to_path_buf),
        mode: ModeArg::Auto,
        range: None,
        passes,
        reverse_retries: false,
        chunk: None,
        no_c2: false,
        c2_block: false,
        c2_order: BitOrder::MsbFirst,
        c2_shift: 0,
        read12: false,
        max_samples: None,
        timeout_s: 30,
        json: true,
        drive_state: Default::default(),
        strategy: Default::default(),
    }
}

fn read(sim: SimDrive, a: &ReadArgs) -> (Done, Value) {
    let mut t = MockTransport::new().with_mmc(sim);
    let d = read_with(&mut t, a, Some(65_536), &|| false, &mut |_| {});
    let v = serde_json::from_str(&d.out).unwrap_or(Value::Null);
    (d, v)
}

fn ok_json(d: &Done) -> Value {
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    serde_json::from_str(&d.out).unwrap()
}

fn statuses(map: &Path, sector: u64) -> Vec<char> {
    let m = Mapfile::parse(&fs::read_to_string(map).unwrap()).unwrap();
    let mut out = Vec::new();
    for b in &m.blocks {
        for _ in 0..b.size / sector {
            out.push(b.status.as_char());
        }
    }
    out
}

fn damaged_cd() -> Disc {
    Disc::cd(120, 11)
        .with([30], Damage::Smeared)
        .with([60, 61], Damage::Hard)
        .with([90], Damage::Light)
}

#[test]
fn parses_dsr_commands() {
    assert_eq!(
        parse(&s(&[
            "init",
            "x.dsr",
            "--sector-size",
            "2352",
            "--medium=cd",
            "--preserve-timing"
        ])),
        Ok(Some((
            DsrCmd::Init {
                dir: "x.dsr".into(),
                sector_size: 2352,
                medium: "cd".into(),
                lba_range: None,
                preserve_subchannel: false,
                preserve_timing: true,
            },
            false
        )))
    );
    assert!(parse(&s(&["init", "x.dsr"])).is_err());
    assert!(parse(&s(&["import", "x.dsr", "--image", "a"])).is_err());
    assert!(parse(&s(&["export", "x.dsr", "--format", "mdf", "-o", "a"])).is_err());
    assert!(parse(&s(&["bogus"])).is_err());
    let Ok(Some((DsrCmd::Export { kind, .. }, true))) = parse(&s(&[
        "export", "x.dsr", "-o", "a.cue", "--format", "cue", "--json",
    ])) else {
        panic!("export did not parse");
    };
    assert_eq!(kind, ExportKind::Cue);
    // optical read: --store or --project, not both.
    let r = crate::optical::parse(&s(&["read", "/dev/sr0", "--project", "p.dsr"])).unwrap();
    let Some(crate::optical::OpticalCmd::Read(r)) = r else {
        panic!()
    };
    assert_eq!(r.project, Some(PathBuf::from("p.dsr")));
    assert!(
        crate::optical::parse(&s(&["read", "/dev/sr0", "--project", "p", "--store", "s"])).is_err()
    );
    assert!(crate::optical::parse(&s(&["read", "/dev/sr0"])).is_err());
}

/// Two simulated drives read into one project; merge, export (image, user data,
/// BIN/CUE), info and verify; a flipped byte is caught.
#[test]
fn two_drives_into_one_project() {
    let disc = damaged_cd();
    let dir = TempDir::new("dsr-two");
    let proj = dir.join("cd.dsr");

    // Drive A: one pass. The smeared sector needs a second read.
    let a = SimDrive::new(disc.clone()).named("DRIVE-A", 1);
    let (d, v) = read(a, &read_args(&proj, Some(&proj), 1));
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    assert_eq!(v["project"], p(&proj));
    assert_eq!(v["result"]["recovered"], 117, "{v}");
    // Drive B: two retry passes over what A could not recover.
    let b = SimDrive::new(disc.clone()).named("DRIVE-B", 2);
    let (d, v) = read(b, &read_args(&proj, Some(&proj), 2));
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    assert_eq!(v["result"]["recovered_before"], 117);
    assert_eq!(v["result"]["recovered"], 118, "{v}");
    let passes: Vec<u64> = v["result"]["passes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pass"].as_u64().unwrap())
        .collect();
    assert_eq!(passes, vec![2, 3], "pass numbers continue across drives");

    // The manifest: two drives, three passes with settings and times, the TOC.
    let info = ok_json(&run(&s(&["info", p(&proj), "--json"])));
    let m = &info["result"]["manifest"];
    assert_eq!(m["medium"]["kind"], "cd");
    assert_eq!(m["medium"]["sector_size"], 2352);
    assert_eq!(m["medium"]["lba_range"], serde_json::json!([0, 120]));
    let drives = m["drives"].as_array().unwrap();
    assert_eq!(drives.len(), 2);
    assert!(drives[0]["identity"].as_str().unwrap().contains("DRIVE-A"));
    assert_eq!(drives[1]["product"], "DRIVE-B");
    assert!(drives[1]["identify"]["inquiry"].is_object());
    let ps = m["passes"].as_array().unwrap();
    assert_eq!(ps.len(), 3);
    assert_eq!(ps[0]["drive"], 0);
    assert_eq!(ps[1]["drive"], 1);
    assert_eq!(ps[2]["drive"], 1);
    assert_eq!(ps[0]["settings"]["read_method"], "read-cd-raw-c2");
    assert_eq!(ps[0]["settings"]["c2_order"], "msb");
    assert_eq!(ps[0]["settings"]["speed_requested_kbps"], 0);
    assert_eq!(ps[0]["samples"], 120);
    assert!(ps[1]["started"].is_string() && ps[1]["ended"].is_string());
    let layout = &m["layout"];
    assert_eq!(layout["tracks"][0]["start"], 0);
    assert_eq!(layout["tracks"][0]["end"], 120);
    assert_eq!(layout["source"], "toc");

    // Merge.
    let mv = ok_json(&run(&s(&["merge", p(&proj), "--json"])));
    assert_eq!(mv["result"]["summary"]["sectors"], 120);
    assert_eq!(mv["result"]["resolved"]["summary"]["recovered"], 118);
    assert_eq!(
        mv["result"]["summary"]["sources"].as_array().unwrap().len(),
        2
    );

    // Export the raw image and mapfile.
    let img = dir.join("cd.raw");
    let ev = ok_json(&run(&s(&["export", p(&proj), "-o", p(&img), "--json"])));
    assert_eq!(ev["result"]["not_recovered"], 2);
    let bytes = fs::read(&img).unwrap();
    assert_eq!(bytes.len(), 120 * SECTOR_SIZE);
    let st = statuses(&dir.join("cd.raw.map"), SECTOR_SIZE as u64);
    for (lba, c) in st.iter().enumerate() {
        let bad = lba == 60 || lba == 61;
        assert_eq!(*c, if bad { '-' } else { '+' }, "LBA {lba}");
        if !bad {
            assert_eq!(
                &bytes[lba * SECTOR_SIZE..(lba + 1) * SECTOR_SIZE],
                disc.sectors[lba].as_slice()
            );
        }
    }
    // Never overwrites.
    let d = run(&s(&["export", p(&proj), "-o", p(&img)]));
    assert_eq!(d.code, 1, "{}", d.out);

    // User data.
    let iso = dir.join("cd.iso");
    ok_json(&run(&s(&[
        "export",
        p(&proj),
        "--format",
        "user-data",
        "-o",
        p(&iso),
        "--json",
    ])));
    let u = fs::read(&iso).unwrap();
    assert_eq!(u.len(), 120 * 2048);
    assert_eq!(&u[5 * 2048..6 * 2048], disc.user(5).as_slice());

    // BIN/CUE from the TOC.
    let cue = dir.join("cd.cue");
    let cv = ok_json(&run(&s(&[
        "export",
        p(&proj),
        "--format",
        "cue",
        "-o",
        p(&cue),
        "--json",
    ])));
    assert_eq!(cv["result"]["sectors"], 120);
    let sheet = fs::read_to_string(&cue).unwrap();
    assert!(sheet.contains("FILE \"cd.bin\" BINARY"), "{sheet}");
    assert!(sheet.contains("TRACK 01 MODE1/2352"), "{sheet}");
    assert_eq!(fs::read(dir.join("cd.bin")).unwrap(), bytes);
    let parsed = drivesalvage_formats::open(&cue).unwrap();
    assert_eq!(parsed.layout.tracks.len(), 1);

    // Verify is clean; a flipped byte of the resolved image is caught.
    let vv = ok_json(&run(&s(&["verify", p(&proj), "--json"])));
    assert_eq!(vv["result"]["errors"], serde_json::json!([]), "{vv}");
    let resolved = proj.join(
        m["resolved"]["path"]
            .as_str()
            .unwrap_or("resolved/gen-000001"),
    );
    let image = resolved.join("image");
    let mut b = fs::read(&image).unwrap();
    b[1000] ^= 0x40;
    fs::write(&image, &b).unwrap();
    let d = run(&s(&["verify", p(&proj)]));
    assert_eq!(d.code, 1, "{}", d.out);
    assert!(d.out.contains("checksum mismatch"), "{}", d.out);
    let d = run(&s(&["export", p(&proj), "-o", p(&dir.join("again.raw"))]));
    assert_eq!(d.code, 1);
    assert!(d.err.contains("checksums"), "{}", d.err);
    assert!(
        !dir.join("again.raw").exists(),
        "a failed export leaves nothing"
    );
    // Merging again rebuilds the resolution.
    ok_json(&run(&s(&["merge", p(&proj), "--json"])));
    ok_json(&run(&s(&["verify", p(&proj), "--json"])));
}

/// A store written by `optical read --store` imports into a project, and the
/// project's merge gives the same image and mapfile as `optical merge`.
#[test]
fn imported_store_merges_like_optical_merge() {
    let disc = damaged_cd().with([100], Damage::Flaky(2));
    let dir = TempDir::new("dsr-import");
    let store = dir.join("cd.dsm");
    let (d, _) = read(SimDrive::new(disc.clone()), &read_args(&store, None, 3));
    assert_eq!(d.code, 0, "{}", d.err);
    let before = fs::read(&store).unwrap();

    let m = MergeArgs {
        store: store.clone(),
        out: dir.join("om.img"),
        map: dir.join("om.map"),
        report: None,
        user_data: false,
        range: None,
        no_address_check: false,
        agree: None,
        json: true,
    };
    let d = merge(&m);
    assert_eq!(d.code, 0, "{}", d.err);

    let proj = dir.join("p.dsr");
    ok_json(&run(&s(&[
        "init",
        p(&proj),
        "--sector-size",
        "2352",
        "--medium",
        "cd",
        "--json",
    ])));
    let iv = ok_json(&run(&s(&[
        "import",
        p(&proj),
        "--store",
        p(&store),
        "--json",
    ])));
    assert_eq!(iv["result"]["passes"].as_array().unwrap().len(), 3);
    assert_eq!(
        fs::read(&store).unwrap(),
        before,
        "the source store is not changed"
    );
    ok_json(&run(&s(&["merge", p(&proj), "--json"])));
    let img = dir.join("p.img");
    ok_json(&run(&s(&[
        "export",
        p(&proj),
        "-o",
        p(&img),
        "--map",
        p(&dir.join("p.map")),
        "--json",
    ])));
    assert_eq!(fs::read(&img).unwrap(), fs::read(&m.out).unwrap());
    assert_eq!(
        statuses(&dir.join("p.map"), SECTOR_SIZE as u64),
        statuses(&m.map, SECTOR_SIZE as u64)
    );
    // Importing an image + mapfile (here the merged one) adds cooked-style
    // observations only to a project of the same sector size.
    let d = run(&s(&[
        "import",
        p(&proj),
        "--image",
        p(&img),
        "--map",
        p(&dir.join("p.map")),
    ]));
    assert_eq!(d.code, 0, "{}", d.err);
    ok_json(&run(&s(&["verify", p(&proj), "--json"])));
    let text = run(&s(&["info", p(&proj)]));
    assert!(text.out.contains("import-image"), "{}", text.out);
    assert!(text.out.contains("out of date"), "{}", text.out);
}

/// A project of another sector size is refused before any sector is read.
#[test]
fn project_sector_size_must_match() {
    let dir = TempDir::new("dsr-ss");
    let proj = dir.join("dvd.dsr");
    ok_json(&run(&s(&[
        "init",
        p(&proj),
        "--sector-size",
        "2048",
        "--json",
    ])));
    let sim = SimDrive::new(damaged_cd());
    let log = sim.log.clone();
    let (d, _) = read(sim, &read_args(&proj, Some(&proj), 1));
    assert_eq!(d.code, 1);
    assert!(d.err.contains("2048-byte"), "{}", d.err);
    assert!(log.borrow().reads().is_empty());
}
