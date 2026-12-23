// SPDX-License-Identifier: GPL-3.0-or-later
//! The recovery engine upgrade against the in-process virtual drive: wrong-mode
//! sectors (Form 2 in a cooked read, a session gap), the retry strategy (FUA,
//! varied windows, budget), OmniDrive READ DISC RAW and the live map feed. All
//! data is generated; no real drive is involved.
//!
//! Provenance: our own tests; generated data only.

// Bad sectors are given as lists of LBA ranges.
#![allow(clippy::single_range_in_vec_init)]

use std::cell::RefCell;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::Mode as CdMode;
use drivesalvage_merge::SampleStore;
use drivesalvage_transport::allow_ext::OmniSub;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_vdrive::omnidrive::{in_process_ext, ExtDrive};
use drivesalvage_vdrive::{
    ConditionalSector, DriveConfig, DriveStateModel, MediaKind, Medium, SharedDrive, VirtualDrive,
};
use serde_json::Value;

use super::reader::{read_observed, NoHook};
use super::*;
use crate::mapfeed::{parse_line, MapFeed};
use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// A CUE/BIN of one track in `track` mode ("MODE1" or "MODE2") whose sector
/// `l` has mode `mode(l)`. Returns the cue and the raw sectors.
fn cue(
    dir: &TempDir,
    n: i32,
    track: &str,
    mode: impl Fn(i32) -> CdMode,
) -> (PathBuf, Vec<[u8; 2352]>) {
    let mut rng = Rng::new(11);
    let sectors: Vec<[u8; 2352]> = (0..n)
        .map(|l| random_sector(&mut rng, mode(l), l))
        .collect();
    fs::write(dir.join("disc.bin"), sectors.concat()).unwrap();
    let c = dir.join("disc.cue");
    fs::write(
        &c,
        format!("FILE \"disc.bin\" BINARY\n  TRACK 01 {track}/2352\n    INDEX 01 00:00:00\n"),
    )
    .unwrap();
    (c, sectors)
}

fn drive(image: &Path, kind: MediaKind, bad: &[Range<i64>]) -> SharedDrive {
    let cfg = DriveConfig {
        drive_state: DriveStateModel {
            conditional: bad
                .iter()
                .map(|r| ConditionalSector {
                    lbas: r.clone(),
                    // Never this slow: always fails.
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
        Medium::open(image, Some(kind)).unwrap(),
    ))
}

/// Records every CDB, and refuses reads touching `refuse` with ILLEGAL
/// REQUEST 64h/00h (as a drive does in the gap between sessions).
struct Logged<D: MmcDevice> {
    inner: D,
    cdbs: Rc<RefCell<Vec<Vec<u8>>>>,
    refuse: Range<i64>,
}

impl<D: MmcDevice> MmcDevice for Logged<D> {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.cdbs.borrow_mut().push(cdb.to_vec());
        let span = match cdb[0] {
            0x28 => Some((
                u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]) as i64,
                i64::from(u16::from_be_bytes([cdb[7], cdb[8]])),
            )),
            0xa8 => Some((
                u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]) as i64,
                i64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]])),
            )),
            0xbe => Some((
                i32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]) as i64,
                (i64::from(cdb[6]) << 16) | (i64::from(cdb[7]) << 8) | i64::from(cdb[8]),
            )),
            _ => None,
        };
        if let Some((l, n)) = span {
            if l < self.refuse.end && self.refuse.start < l + n {
                return MmcReply::sense(5, 0x64, 0);
            }
        }
        self.inner.execute(cdb, buf)
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.inner.execute_out(cdb, data)
    }
}

type Cdbs = Rc<RefCell<Vec<Vec<u8>>>>;

fn logged(ext: ExtDrive, refuse: Range<i64>) -> (MockTransport, Cdbs) {
    let cdbs: Cdbs = Rc::default();
    let t = MockTransport::new().with_mmc(Logged {
        inner: ext,
        cdbs: cdbs.clone(),
        refuse,
    });
    (t, cdbs)
}

fn read_cmd(dir: &TempDir, extra: &[&str]) -> ReadArgs {
    let store = dir.join("store.dss");
    let mut v = s(&[
        "read",
        "/dev/vd",
        "--store",
        store.to_str().unwrap(),
        "--json",
        // These tests pin the reads of each pass: no skipping (skip_tests.rs).
        "--no-skip",
    ]);
    v.extend(s(extra));
    match parse(&v).unwrap() {
        Some(OpticalCmd::Read(a)) => a,
        o => panic!("{o:?}"),
    }
}

fn run(t: &mut MockTransport, a: &ReadArgs) -> Value {
    let d = read_with(t, a, Some(65_536), &|| false, &mut |_| {});
    assert!(d.code == 0, "{} {}", d.err, d.out);
    serde_json::from_str::<Value>(&d.out).unwrap()["result"].clone()
}

fn reads(cdbs: &Cdbs) -> usize {
    cdbs.borrow()
        .iter()
        .filter(|c| matches!(c[0], 0x28 | 0xa8 | 0xbe | 0xc0))
        .count()
}

#[test]
fn cooked_video_cd_reads_form2_raw_and_never_retries_it() {
    // A Video CD-like track: Form 1 (ISO 9660 part), then Form 2 (MPEG), with
    // four Form 1 sectors inside the Form 2 run.
    let dir = TempDir::new("eng-vcd");
    let n = 300;
    let form1 = |l: i32| l < 40 || (150..154).contains(&l);
    let (c, sectors) = cue(&dir, n, "MODE2", |l| {
        if form1(l) {
            CdMode::Mode2Form1
        } else {
            CdMode::Mode2Form2
        }
    });
    let (mut t, cdbs) = logged(ExtDrive::new(drive(&c, MediaKind::CdRom, &[])), 0..0);
    let a = read_cmd(&dir, &["--mode", "cooked"]);
    let r = run(&mut t, &a);
    assert_eq!(r["recovered"], 44, "{r}");
    assert_eq!(r["wrong_mode"], 256);
    assert_eq!(r["unrecovered"], 0);
    assert_eq!(
        r["wrong_mode_ranges"],
        serde_json::json!([[40, 150], [154, 300]])
    );
    assert_eq!(r["passes"].as_array().unwrap().len(), 1, "nothing to retry");
    let p = &r["passes"][0];
    assert_eq!(p["wrong_mode_samples"], 256);
    // The 64 KiB transfer limit fits 27 raw sectors, so chunks are 27 long:
    // 27..40 and 150..154 come from READ CD.
    assert_eq!(r["method"], "read10");
    assert_eq!(p["raw_fallback_sectors"], 13 + 4);
    // About two commands per 32-sector chunk, not one per sector.
    assert!(reads(&cdbs) <= 25, "{} reads", reads(&cdbs));
    // The user data of every Form 1 sector is the image's.
    let (mut store, _) = SampleStore::open_or_create(&dir.join("store.dss"), 2048).unwrap();
    for l in (0..n).filter(|&l| form1(l)) {
        let got = store.samples(i64::from(l)).unwrap();
        let data = got.iter().find_map(|s| s.bytes()).unwrap();
        assert_eq!(data, &sectors[l as usize][24..2072], "LBA {l}");
    }
    // A second run has nothing to do.
    let r2 = run(&mut t, &a);
    assert_eq!(r2["passes"].as_array().unwrap().len(), 0, "{r2}");
    assert_eq!(r2["wrong_mode"], 256);
}

#[test]
fn without_raw_fallback_form2_is_reported_not_retried() {
    let dir = TempDir::new("eng-vcd-nofb");
    let (c, _) = cue(&dir, 200, "MODE2", |l| {
        if l < 40 {
            CdMode::Mode2Form1
        } else {
            CdMode::Mode2Form2
        }
    });
    let (mut t, cdbs) = logged(ExtDrive::new(drive(&c, MediaKind::CdRom, &[])), 0..0);
    let a = read_cmd(&dir, &["--mode", "cooked", "--no-raw-fallback"]);
    let r = run(&mut t, &a);
    assert_eq!(
        (r["recovered"].as_u64(), r["wrong_mode"].as_u64()),
        (Some(40), Some(160)),
        "{r}"
    );
    assert_eq!(r["unrecovered"], 0);
    assert_eq!(r["passes"].as_array().unwrap().len(), 1);
    assert!(cdbs.borrow().iter().all(|c| c[0] != 0xbe), "no READ CD");
    // Chunk 32..64 one sector at a time (24 refusals), then two commands per
    // refused chunk.
    assert!(reads(&cdbs) <= 2 + 33 + 2 * 5, "{} reads", reads(&cdbs));
}

#[test]
fn session_gap_is_wrong_mode_in_few_commands() {
    // A refused stretch (like the gap between two sessions) inside a Mode 1
    // disc, refused by READ (10) and READ CD alike.
    let dir = TempDir::new("eng-gap");
    let (c, sectors) = cue(&dir, 1300, "MODE1", |_| CdMode::Mode1);
    let gap = 100..1100;
    let (mut t, cdbs) = logged(ExtDrive::new(drive(&c, MediaKind::CdR, &[])), gap.clone());
    let a = read_cmd(&dir, &["--mode", "cooked", "--passes", "3"]);
    let r = run(&mut t, &a);
    assert_eq!(
        r["wrong_mode_ranges"],
        serde_json::json!([[100, 1100]]),
        "{r}"
    );
    assert_eq!(
        (r["recovered"].as_u64(), r["unrecovered"].as_u64()),
        (Some(300), Some(0))
    );
    assert_eq!(r["passes"].as_array().unwrap().len(), 1);
    // Per refused chunk: READ (10), READ CD, one READ CD of its last sector.
    assert!(
        reads(&cdbs) <= 250,
        "{} reads for a 1000-sector gap",
        reads(&cdbs)
    );
    let (mut store, _) = SampleStore::open_or_create(&dir.join("store.dss"), 2048).unwrap();
    for l in [0usize, 99, 1100, 1299] {
        let got = store.samples(l as i64).unwrap();
        assert_eq!(
            got.iter().find_map(|s| s.bytes()).unwrap(),
            &sectors[l][16..2064]
        );
    }
}

#[test]
fn raw_mode_gap_is_wrong_mode_too() {
    let dir = TempDir::new("eng-gap-raw");
    let (c, _) = cue(&dir, 400, "MODE1", |_| CdMode::Mode1);
    let (mut t, cdbs) = logged(ExtDrive::new(drive(&c, MediaKind::CdR, &[])), 64..300);
    let a = read_cmd(&dir, &["--mode", "raw", "--no-c2", "--passes", "2"]);
    let r = run(&mut t, &a);
    assert_eq!(
        r["wrong_mode_ranges"],
        serde_json::json!([[64, 300]]),
        "{r}"
    );
    assert_eq!(r["recovered"], 164);
    assert_eq!(r["passes"].as_array().unwrap().len(), 1);
    // Chunks 64..96 and 288..320 one sector at a time, two commands per chunk
    // inside the gap.
    assert!(reads(&cdbs) <= 90, "{} reads", reads(&cdbs));
}

#[test]
fn fua_retries_get_past_the_cache() {
    let dir = TempDir::new("eng-fua");
    let (c, _) = cue(&dir, 128, "MODE1", |_| CdMode::Mode1);
    let mk = || {
        let mut e = ExtDrive::new(drive(&c, MediaKind::CdRom, &[]));
        e.fua_only = vec![50..53];
        e
    };
    // Without FUA the cached failure stays.
    let plain = mk();
    let (mut t, _) = logged(plain, 0..0);
    let r = run(
        &mut t,
        &read_cmd(&dir, &["--mode", "cooked", "--passes", "3"]),
    );
    assert_eq!(r["unrecovered"], 3, "{r}");
    // With FUA the retry pass reads them.
    let dir2 = TempDir::new("eng-fua2");
    let e = mk();
    let counters = e.counters.clone();
    let (mut t, cdbs) = logged(e, 0..0);
    let r = run(
        &mut t,
        &read_cmd(
            &dir2,
            &["--mode", "cooked", "--passes", "3", "--fua-retries"],
        ),
    );
    assert_eq!(
        (r["recovered"].as_u64(), r["unrecovered"].as_u64()),
        (Some(128), Some(0)),
        "{r}"
    );
    assert_eq!(r["passes"][1]["fua_reads"], 3);
    assert_eq!(counters.fua.get(), 3);
    assert!(cdbs.borrow().iter().any(|c| c[0] == 0xa8 && c[1] == 0x08));
    assert!(t.sent().contains(&"READ (12) FUA"));
    // Raw READ CD has no FUA bit: refused before anything is read.
    let dir3 = TempDir::new("eng-fua3");
    let (mut t, cdbs) = logged(mk(), 0..0);
    let d = read_with(
        &mut t,
        &read_cmd(&dir3, &["--mode", "raw", "--fua-retries"]),
        None,
        &|| false,
        &mut |_| {},
    );
    assert_eq!(d.code, 1);
    assert!(d.err.contains("FUA"), "{}", d.err);
    assert_eq!(reads(&cdbs), 0);
}

#[test]
fn fua_retries_are_refused_on_open_recordable_media() {
    use super::probe::probe;
    let dir = TempDir::new("eng-fua-r");
    let (c, _) = cue(&dir, 64, "MODE1", |_| CdMode::Mode1);
    let mut t = in_process_ext(ExtDrive::new(drive(&c, MediaKind::CdR, &[])));
    let mut r = probe(&mut t).unwrap();
    let a = read_cmd(&dir, &["--mode", "cooked", "--fua-retries"]);
    if let Some(d) = r.disc.as_mut() {
        d.disc_status = 1;
    }
    if let Some(c) = r.configuration.as_mut() {
        c.current_profile = 0x09;
    }
    let e = plan_read(&r, &a, None).unwrap_err();
    assert!(e.contains("ROM media and finalized"), "{e}");
    if let Some(d) = r.disc.as_mut() {
        d.disc_status = 2;
    }
    assert!(plan_read(&r, &a, None).is_ok());
}

/// The READ (10) CDBs of retry pass `pass` (1-based over the run).
fn transfer_lengths(cdbs: &[Vec<u8>]) -> Vec<(u32, u16)> {
    cdbs.iter()
        .filter(|c| c[0] == 0x28)
        .map(|c| {
            (
                u32::from_be_bytes([c[2], c[3], c[4], c[5]]),
                u16::from_be_bytes([c[7], c[8]]),
            )
        })
        .collect()
}

#[test]
fn varied_retries_change_size_and_direction() {
    let dir = TempDir::new("eng-vary");
    let (c, _) = cue(&dir, 128, "MODE1", |_| CdMode::Mode1);
    let (mut t, cdbs) = logged(ExtDrive::new(drive(&c, MediaKind::CdRom, &[70..72])), 0..0);
    let a = read_cmd(
        &dir,
        &[
            "--mode",
            "cooked",
            "--passes",
            "4",
            "--vary-retries",
            "--no-raw-fallback",
        ],
    );
    let r = run(&mut t, &a);
    assert_eq!(r["unrecovered"], 2, "{r}");
    let all = transfer_lengths(&cdbs.borrow());
    // Forward: 4 chunks, then chunk 64..96 failed and was read one at a time.
    let retries = &all[4 + 32..];
    // Pass 2: windows of 1 from below, ascending: 70, 71.
    // Pass 3: windows of 2 from above, descending: 71..73 then 70..72.
    // Pass 4: windows of 4 from below, ascending: 67..71 then 68..72.
    assert_eq!(
        retries,
        &[(70, 1), (71, 1), (71, 2), (70, 2), (67, 4), (68, 4)],
        "{all:?}"
    );
}

#[test]
fn retry_budget_limits_reads_per_bad_range() {
    let dir = TempDir::new("eng-budget");
    let (c, _) = cue(&dir, 128, "MODE1", |_| CdMode::Mode1);
    let (mut t, cdbs) = logged(
        ExtDrive::new(drive(&c, MediaKind::CdRom, &[40..43, 90..91])),
        0..0,
    );
    let a = read_cmd(
        &dir,
        &[
            "--mode",
            "cooked",
            "--passes",
            "5",
            "--retry-budget",
            "2",
            "--no-raw-fallback",
        ],
    );
    let r = run(&mut t, &a);
    assert_eq!(
        r["budget_exhausted"],
        serde_json::json!([[40, 43], [90, 91]]),
        "{r}"
    );
    let retried: u64 = r["passes"]
        .as_array()
        .unwrap()
        .iter()
        .skip(1)
        .map(|p| p["retry_sectors"].as_u64().unwrap())
        .sum();
    assert_eq!(retried, 4, "2 per range");
    let all = transfer_lengths(&cdbs.borrow());
    assert_eq!(all.len(), 4 + 32 + 32 + 4, "{all:?}");
}

fn omni_cfg(
    media: drivesalvage_core::mmc::MediaFamily,
    range: Range<i64>,
    c2: bool,
) -> ReaderConfig {
    let mut cfg = ReaderConfig::new(Mode::OmniRaw, range, "DSTEST OMNI");
    cfg.omni = Some(omni::request(media, c2).unwrap());
    cfg.passes = 3;
    cfg
}

#[test]
fn omnidrive_dvd_raw_sectors_are_checked_and_retried() {
    use drivesalvage_core::mmc::MediaFamily;
    let dir = TempDir::new("eng-omni-dvd");
    let iso = dir.join("disc.iso");
    let data: Vec<u8> = (0..96 * 2048u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    fs::write(&iso, &data).unwrap();
    let mut e = ExtDrive::new(drive(&iso, MediaKind::DvdRom, &[20..22]));
    e.omnidrive = true;
    let counters = e.counters.clone();
    let mut t = in_process_ext(e);
    let cfg = omni_cfg(MediaFamily::Dvd, 0..96, false);
    let (mut store, _) = SampleStore::open_or_create(&dir.join("dvd.dss"), 2064).unwrap();
    let r = read_observed(
        &mut t,
        &mut store,
        &cfg,
        &|| false,
        &mut |_| {},
        &mut NoHook,
        &mut NoMap,
    )
    .unwrap();
    assert_eq!((r.recovered, r.unrecovered), (94, 2), "{r:?}");
    assert_eq!(r.method, "omnidrive-raw-dvd");
    assert_eq!(r.passes.len(), 3, "the two bad sectors are retried");
    assert!(counters.omni.get() >= 3 + 2);
    assert!(t.sent().iter().all(|n| *n != "READ (10)"));
    assert!(t.sent().contains(&"OMNIDRIVE READ DISC RAW"));
    for l in [0usize, 19, 22, 95] {
        let got = store.samples(l as i64).unwrap();
        let raw = got.iter().find_map(|s| s.bytes()).unwrap();
        let info = drivesalvage_merge::dvd::analyze(raw).unwrap();
        assert!(info.ied_ok && info.edc_ok);
        assert_eq!(info.psn, 0x30000 + l as u32);
        assert_eq!(&raw[12..2060], &data[l * 2048..(l + 1) * 2048]);
    }
}

#[test]
fn omnidrive_cd_with_c2_and_bd_lengths() {
    use drivesalvage_core::mmc::MediaFamily;
    let dir = TempDir::new("eng-omni-cd");
    let (c, sectors) = cue(&dir, 64, "MODE1", |_| CdMode::Mode1);
    let mut e = ExtDrive::new(drive(&c, MediaKind::CdRom, &[]));
    e.omnidrive = true;
    let mut t = in_process_ext(e);
    let mut cfg = omni_cfg(MediaFamily::Cd, 0..64, false);
    // The wiki's sub-channel option is accepted by the allow-list; the reader
    // stores the main channel.
    cfg.omni.as_mut().unwrap().sub = OmniSub::SubQ;
    let (mut store, _) = SampleStore::open_or_create(&dir.join("cd.dss"), 2352).unwrap();
    let r = read_observed(
        &mut t,
        &mut store,
        &cfg,
        &|| false,
        &mut |_| {},
        &mut NoHook,
        &mut NoMap,
    )
    .unwrap();
    assert_eq!(r.recovered, 64, "{r:?}");
    let got = store.samples(33).unwrap();
    assert_eq!(got[0].bytes().unwrap(), &sectors[33][..]);

    let iso = dir.join("bd.iso");
    fs::write(&iso, vec![7u8; 32 * 2048]).unwrap();
    let mut e = ExtDrive::new(drive(&iso, MediaKind::BdRom, &[]));
    e.omnidrive = true;
    let mut t = in_process_ext(e);
    let cfg = omni_cfg(MediaFamily::Bd, 0..32, false);
    let (mut store, _) = SampleStore::open_or_create(&dir.join("bd.dss"), 2070).unwrap();
    let r = read_observed(
        &mut t,
        &mut store,
        &cfg,
        &|| false,
        &mut |_| {},
        &mut NoHook,
        &mut NoMap,
    )
    .unwrap();
    // No check is known for the BD raw layout: voted, not verified.
    assert_eq!(r.untried, 0, "{r:?}");
    assert_eq!(store.samples(5).unwrap()[0].bytes().unwrap().len(), 2070);
}

#[test]
fn omnidrive_is_refused_unless_the_drive_is_identified() {
    let dir = TempDir::new("eng-omni-refuse");
    let (c, _) = cue(&dir, 64, "MODE1", |_| CdMode::Mode1);
    let mut e = ExtDrive::new(drive(&c, MediaKind::CdRom, &[]));
    e.omnidrive = true;
    let (mut t, cdbs) = logged(e, 0..0);
    let d = read_with(
        &mut t,
        &read_cmd(&dir, &["--omnidrive"]),
        None,
        &|| false,
        &mut |_| {},
    );
    assert_eq!(d.code, 1);
    assert!(
        d.err.contains("not identified as running OmniDrive"),
        "{}",
        d.err
    );
    assert_eq!(reads(&cdbs), 0);
    assert!(parse(&s(&[
        "read",
        "/dev/x",
        "--store",
        "s",
        "--omnidrive",
        "--mode",
        "cooked"
    ]))
    .is_err());
}

#[test]
fn map_feed_follows_the_read() {
    let dir = TempDir::new("eng-map");
    let (c, _) = cue(&dir, 200, "MODE2", |l| {
        if l < 100 {
            CdMode::Mode2Form1
        } else {
            CdMode::Mode2Form2
        }
    });
    let (mut t, _) = logged(ExtDrive::new(drive(&c, MediaKind::CdRom, &[30..33])), 0..0);
    let a = read_cmd(&dir, &["--mode", "cooked", "--passes", "2"]);
    let mut feed = MapFeed::new(Vec::new(), "lba", 0, 0, 0).with_interval(Duration::ZERO);
    let d = read_with_map(&mut t, &a, Some(65_536), &|| false, &mut |_| {}, &mut feed);
    assert_eq!(d.code, 0, "{}", d.err);
    let out = String::from_utf8(feed.into_inner()).unwrap();
    let mut cells = vec![' '; 200];
    let mut first = true;
    for line in out.lines() {
        let (full, runs) = parse_line(line).unwrap();
        assert_eq!(full, first);
        first = false;
        for (s, n, ch) in runs {
            for i in s..s + n {
                cells[i as usize] = ch;
            }
        }
    }
    let want: Vec<char> = (0..200)
        .map(|l| match l {
            30..=32 => '-',
            l if l >= 100 => 'M',
            _ => '+',
        })
        .collect();
    assert_eq!(cells, want);
    let v: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(v["result"]["wrong_mode"], 100);
}

// ---- Skipping and gap filling (reader.rs module docs) ----------------------

/// [`drive`] whose failing sectors take `delay` each, as a drive's internal
/// retries do.
fn slow_drive(image: &Path, bad: &[Range<i64>], delay: Duration) -> ExtDrive {
    let cfg = DriveConfig {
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
    let mut d =
        VirtualDrive::with_medium(cfg, Medium::open(image, Some(MediaKind::CdRom)).unwrap());
    d.set_failure_delay(delay);
    ExtDrive::new(SharedDrive::new(d))
}

/// A sanded patch: a short bad run every revolution-like stride.
fn sanded(area: Range<i64>, stride: usize, run: i64) -> Vec<Range<i64>> {
    area.step_by(stride).map(|l| l..l + run).collect()
}

fn skip_cfg(n: i64, passes: u32) -> ReaderConfig {
    let mut cfg = ReaderConfig::new(Mode::Cooked, 0..n, "DSTEST SKIP");
    cfg.passes = passes;
    cfg
}

/// Answers a medium error with GOOD status and a short transfer, as a USB
/// bridge in front of a Panasonic UJ272 did on a sanded CD-R.
struct ShortOnError<D: MmcDevice>(D);

impl<D: MmcDevice> MmcDevice for ShortOnError<D> {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        match self.0.execute(cdb, buf) {
            MmcReply::Check { sense, .. } if sense.get(2).map(|k| k & 0x0f) == Some(3) => {
                MmcReply::Good {
                    transferred: buf.len().min(598),
                }
            }
            r => r,
        }
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.0.execute_out(cdb, data)
    }
}

#[test]
fn short_transfers_on_bad_sectors_fail_the_sectors_not_the_run() {
    let dir = TempDir::new("eng-short");
    let n = 1000;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    // A solid bad run longer than the 8 transport failures that stop a run,
    // and a sanded patch after it.
    let mut bad = vec![300..330];
    bad.extend(sanded(500..700, 19, 3));
    let bad_count: i64 = bad.iter().map(|r| r.end - r.start).sum();
    let mut t =
        MockTransport::new().with_mmc(ShortOnError(slow_drive(&c, &bad, Duration::from_millis(0))));
    let (r, _) = observe(&mut t, &dir, &skip_cfg(n, 2));
    assert!(!r.interrupted, "{r:?}");
    assert!(r.stopped.is_none(), "{:?}", r.stopped);
    assert_eq!(r.untried, 0, "{r:?}");
    assert_eq!(r.unrecovered, bad_count as u64, "{r:?}");
    assert_eq!(r.recovered, (n - bad_count) as u64, "{r:?}");
}

fn observe(t: &mut MockTransport, dir: &TempDir, cfg: &ReaderConfig) -> (ReadReport, Vec<Event>) {
    let (mut store, _) = SampleStore::open_or_create(&dir.join("skip.dss"), 2048).unwrap();
    let mut ev = Vec::new();
    let r = read_observed(
        t,
        &mut store,
        cfg,
        &|| false,
        &mut |e| ev.push(e),
        &mut NoHook,
        &mut NoMap,
    )
    .unwrap();
    (r, ev)
}

#[test]
fn a_sanded_patch_is_skipped_first_then_filled_from_both_edges() {
    let dir = TempDir::new("eng-skip");
    let n = 3000;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    let bad = sanded(1000..1600, 16, 2);
    let bad_count: i64 = bad.iter().map(|r| r.end - r.start).sum();
    let (mut t, cdbs) = logged(slow_drive(&c, &bad, Duration::from_millis(2)), 0..0);
    let (r, _) = observe(&mut t, &dir, &skip_cfg(n, 3));
    // Pass 1 never reads single sectors: failed chunks are left untried and
    // the rest of the disc is read first. Smaller reads find most of the
    // good sectors between the bad ones (2 in every 16).
    let p1 = &r.passes[0];
    assert_eq!(p1.failed_samples, 0, "{p1:?}");
    assert!(p1.skipped_sectors >= bad_count as u64, "{p1:?}");
    assert!(p1.skipped_sectors <= 250, "{p1:?}");
    assert!(p1.smaller_reads > 0, "{p1:?}");
    let lens = transfer_lengths(&cdbs.borrow());
    let first_single = lens.iter().position(|&(_, n)| n == 1).unwrap();
    let last_chunk = lens.iter().position(|&(l, _)| l == 2976).unwrap();
    assert!(
        last_chunk < first_single,
        "the end of the disc before any single read"
    );
    // Pass 2 fills the gaps: every sector read, each bad one met once.
    let p2 = &r.passes[1];
    assert_eq!(p2.failed_samples, bad_count as u64, "{p2:?}");
    assert_eq!(r.untried, 0);
    assert_eq!(r.recovered, (n - bad_count) as u64, "{r:?}");
    assert_eq!(r.unrecovered, bad_count as u64);
    // The fill reads inwards: the first single read of the gap after LBA 992
    // is at its left edge, and the right edge is read before the middle.
    let fill: Vec<(u32, u16)> = lens[first_single - 1..].to_vec();
    assert!(fill.iter().any(|&(l, _)| l >= 1580), "{fill:?}");
}

/// LBAs of `range` that pass `pass` read data for.
fn read_in_pass(dir: &TempDir, pass: u32, range: Range<i64>) -> usize {
    let (mut store, _) = SampleStore::open_or_create(&dir.join("skip.dss"), 2048).unwrap();
    range
        .filter(|&l| {
            store.samples(l).unwrap().iter().any(|s| {
                s.pass == pass && matches!(s.outcome, drivesalvage_merge::ReadOutcome::Data { .. })
            })
        })
        .count()
}

#[test]
fn the_sweep_reads_between_periodic_damage_and_still_jumps_solid_areas() {
    // As on a sanded CD-R: 2 bad sectors every 20, where every 16-32 sector
    // chunk fails; then a solid bad block.
    let dir = TempDir::new("eng-adapt");
    let n = 3000;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    let mut bad = sanded(1000..1600, 20, 2);
    bad.push(2000..2400);
    let bad_count: i64 = bad.iter().map(|r| r.end - r.start).sum();
    let (mut t, cdbs) = logged(slow_drive(&c, &bad, Duration::from_millis(1)), 0..0);
    // Jumps up to 256 sectors (the automatic limit is 1/128 of the range,
    // too small to show growing jumps on 3000 sectors).
    let mut cfg = skip_cfg(n, 2);
    cfg.skip_max = Some(256);
    let (r, _) = observe(&mut t, &dir, &cfg);
    let p1 = r.passes[0].clone();
    assert_eq!(p1.failed_samples, 0, "{p1:?}");
    // Most good sectors of the sanded area are read in the first pass
    // (540 good of 600; at the smallest read 4 of every 5 reads succeed).
    let sanded_read = read_in_pass(&dir, p1.pass, 1000..1600);
    assert!(sanded_read >= 420, "{sanded_read} {p1:?}");
    // The solid block costs only a few reads before the jumps.
    let lens = transfer_lengths(&cdbs.borrow());
    let first_single = lens.iter().position(|&(_, n)| n == 1).unwrap();
    let in_block = lens[..first_single]
        .iter()
        .filter(|&&(l, k)| i64::from(l) < 2400 && i64::from(l) + i64::from(k) > 2000)
        .count();
    assert!(in_block <= 8, "{in_block} reads in the solid block");
    assert!(read_in_pass(&dir, p1.pass, 2000..2400) == 0);
    // Everything after the block is read in pass 1 too.
    assert_eq!(read_in_pass(&dir, p1.pass, 2600..3000), 400);
    // Pass 2 fills the rest; each bad sector is met once.
    assert_eq!(r.untried, 0, "{r:?}");
    assert_eq!(r.unrecovered, bad_count as u64);
    assert_eq!(r.recovered, (n - bad_count) as u64);
}

#[test]
fn the_fill_stays_on_its_edge_through_spread_damage() {
    let dir = TempDir::new("eng-filledge");
    let n = 800;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    // A solid start, then one bad sector in every 9.
    let mut bad = vec![200..230];
    bad.extend(sanded(230..500, 9, 1));
    let bad_count: i64 = bad.iter().map(|r| r.end - r.start).sum();
    let (mut t, cdbs) = logged(slow_drive(&c, &bad, Duration::ZERO), 0..0);
    let (r, _) = observe(&mut t, &dir, &skip_cfg(n, 2));
    assert_eq!(r.untried, 0, "{r:?}");
    assert_eq!(r.unrecovered, bad_count as u64);
    // Single reads in the fill: a switch of edge shows as a jump of more
    // than a chunk between two single reads of one gap. Each bad sector
    // used to cause one; now only runs of 3 bad sectors do.
    let lens = transfer_lengths(&cdbs.borrow());
    let first_single = lens.iter().position(|&(_, n)| n == 1).unwrap();
    let singles: Vec<i64> = lens[first_single..]
        .iter()
        .filter(|&&(_, n)| n == 1)
        .map(|&(l, _)| i64::from(l))
        .collect();
    let switches = singles
        .windows(2)
        .filter(|w| (w[1] - w[0]).abs() > 32)
        .count();
    let spread_bad = bad_count - 30;
    assert!(
        (switches as i64) < spread_bad / 3,
        "{switches} edge switches for {spread_bad} spread bad sectors"
    );
}

#[test]
fn without_skipping_pass_1_reads_every_bad_sector_singly() {
    let dir = TempDir::new("eng-noskip");
    let n = 1000;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    let bad = sanded(300..500, 16, 2);
    let (mut t, _) = logged(slow_drive(&c, &bad, Duration::from_millis(3)), 0..0);
    let mut cfg = skip_cfg(n, 1);
    cfg.skip = false;
    cfg.slow_failure = Duration::from_millis(1);
    let (r, _) = observe(&mut t, &dir, &cfg);
    assert_eq!(r.passes[0].failed_samples, 26, "{:?}", r.passes[0]);
    assert_eq!(r.passes[0].skipped_sectors, 0);
    assert!(r.slow_failures >= 26, "{r:?}");
    assert!(r.slowest_failure_ms >= 3, "{r:?}");
}

#[test]
fn one_pass_sweeps_and_fills_so_nothing_is_left_untried() {
    let dir = TempDir::new("eng-skip1");
    let n = 800;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    let bad = [100..104, 400..401, 650..660];
    let (mut t, _) = logged(slow_drive(&c, &bad, Duration::ZERO), 0..0);
    let (r, _) = observe(&mut t, &dir, &skip_cfg(n, 1));
    assert_eq!(r.passes.len(), 1);
    assert!(r.passes[0].skipped_sectors > 0);
    assert_eq!(r.untried, 0, "{r:?}");
    assert_eq!(r.unrecovered, 15);
    assert_eq!(
        r.unrecovered_ranges,
        vec![[100, 104], [400, 401], [650, 660]]
    );
}

#[test]
fn gap_time_moves_on_to_the_next_gap() {
    let dir = TempDir::new("eng-gaptime");
    let n = 1200;
    let (c, _) = cue(&dir, n as i32, "MODE1", |_| CdMode::Mode1);
    // Two dense bad areas; each failure takes 10 ms.
    let mut bad = sanded(200..400, 4, 2);
    bad.extend(sanded(800..1000, 4, 2));
    let (mut t, _) = logged(slow_drive(&c, &bad, Duration::from_millis(10)), 0..0);
    let mut cfg = skip_cfg(n, 2);
    cfg.gap_time = Some(Duration::from_millis(60));
    let (r, _) = observe(&mut t, &dir, &cfg);
    let p2 = &r.passes[1];
    assert!(p2.deferred_sectors > 0, "{p2:?}");
    assert!(r.untried > 0);
    // Both areas got reads in pass 2, not only the first.
    let (mut store, _) = SampleStore::open_or_create(&dir.join("skip.dss"), 2048).unwrap();
    let pass = r.passes[1].pass;
    let mut read_in = |range: Range<i64>| {
        range
            .into_iter()
            .any(|l| store.samples(l).unwrap().iter().any(|s| s.pass == pass))
    };
    assert!(read_in(150..450));
    assert!(read_in(750..1050));
}

#[test]
fn skip_options_parse() {
    let dir = TempDir::new("eng-skipargs");
    let store = dir.join("s.dss");
    let p = |extra: &[&str]| {
        let mut v = s(&["read", "/dev/vd", "--store", store.to_str().unwrap()]);
        v.extend(s(extra));
        parse(&v)
    };
    let Ok(Some(OpticalCmd::Read(a))) = p(&["--skip-max", "512", "--gap-time", "30"]) else {
        panic!()
    };
    assert_eq!(a.strategy.skip_max, Some(512));
    assert_eq!(a.strategy.gap_time, Some(30));
    assert!(!a.strategy.no_skip);
    let Ok(Some(OpticalCmd::Read(a))) = p(&["--no-skip"]) else {
        panic!()
    };
    assert!(a.strategy.no_skip);
    assert!(p(&["--gap-time", "0"]).is_err());
    assert!(p(&["--skip-max", "0"]).is_err());
}
