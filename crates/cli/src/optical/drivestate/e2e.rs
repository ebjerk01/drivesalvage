// SPDX-License-Identifier: GPL-3.0-or-later
//! `optical read` with drive-state changes against the in-process virtual
//! drive: what is set, what the drive reports back, and that everything is
//! restored on every path (finished, stopped, failed, medium removed, reset,
//! early return, panic). No real drive is involved.
//!
//! Provenance: our own tests; the drive is the in-process virtual drive and all
//! data is generated.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::{BitOrder, Mode};
use drivesalvage_core::Effect;
use drivesalvage_merge::SampleStore;
use drivesalvage_transport::allow_mmc::MMC_ALLOW_LIST;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_vdrive::{
    in_process_shared, ConditionalSector, DriveConfig, DriveStateModel, MediaKind, Medium,
    SharedDrive, VirtualDrive,
};
use serde_json::{json, Value};

use super::{DriveStateArgs, SpeedArg};
use crate::optical::{parse, read_with, Event, ModeArg, OpticalCmd, ReadArgs, ReadStrategy};
use crate::testutil::TempDir;
use crate::Done;

const SECTORS: usize = 60;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// A 60-sector Mode 1 CUE/BIN.
fn cd(dir: &TempDir) -> PathBuf {
    let mut rng = Rng::new(5);
    let bin: Vec<u8> = (0..SECTORS as i32)
        .flat_map(|l| random_sector(&mut rng, Mode::Mode1, l))
        .collect();
    fs::write(dir.join("disc.bin"), &bin).unwrap();
    let cue = dir.join("disc.cue");
    fs::write(
        &cue,
        "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    cue
}

/// A 64-block ISO image.
fn iso(dir: &TempDir) -> PathBuf {
    let p = dir.join("disc.iso");
    let data: Vec<u8> = (0..64 * 2048u32).map(|i| (i * 7 % 251) as u8).collect();
    fs::write(&p, data).unwrap();
    p
}

/// A drive whose sectors `lbas` read only under `cond`.
fn drive(image: &Path, kind: Option<MediaKind>, cond: Vec<ConditionalSector>) -> SharedDrive {
    let cfg = DriveConfig {
        drive_state: DriveStateModel {
            conditional: cond,
            ..DriveStateModel::default()
        },
        ..DriveConfig::default()
    };
    let m = Medium::open(image, kind).unwrap();
    SharedDrive::new(VirtualDrive::with_medium(cfg, m))
}

fn slow_only(lbas: Range<i64>, max_speed_kbps: u32) -> ConditionalSector {
    ConditionalSector {
        lbas,
        max_speed_kbps: Some(max_speed_kbps),
        min_retry_count: None,
    }
}

fn retries_only(lbas: Range<i64>, min_retry_count: u8) -> ConditionalSector {
    ConditionalSector {
        lbas,
        max_speed_kbps: None,
        min_retry_count: Some(min_retry_count),
    }
}

fn args(device: &Path, store: PathBuf, ds: DriveStateArgs) -> ReadArgs {
    ReadArgs {
        device: device.to_path_buf(),
        store,
        project: None,
        mode: ModeArg::Auto,
        range: None,
        passes: 3,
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
        drive_state: ds,
        // These tests pin the reads of each pass: no skipping (skip_tests.rs).
        strategy: ReadStrategy {
            no_skip: true,
            ..Default::default()
        },
    }
}

fn allow(
    read_speed: Option<SpeedArg>,
    retry_speed: Option<SpeedArg>,
    drive_retries: Option<u8>,
) -> DriveStateArgs {
    DriveStateArgs {
        allow: true,
        read_speed,
        retry_speed,
        drive_retries,
        sweep_retries: None,
    }
}

fn result(d: &Done) -> Value {
    let v: Value =
        serde_json::from_str(&d.out).unwrap_or_else(|e| panic!("{e}: {}\n{}", d.out, d.err));
    v["result"].clone()
}

/// Every command sent is on the allow-list; every data-out command is a
/// drive-state entry. Returns the data-out commands as (name, CDB, data).
fn allow_listed(t: &MockTransport) -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let names: BTreeSet<&str> = MMC_ALLOW_LIST.iter().map(|e| e.name).collect();
    for n in t.sent() {
        assert!(names.contains(n), "{n} is not allow-listed");
    }
    let state: BTreeSet<&str> = MMC_ALLOW_LIST
        .iter()
        .filter(|e| e.effect == Effect::DriveState)
        .map(|e| e.name)
        .collect();
    for (n, ..) in t.data_out() {
        assert!(
            state.contains(n),
            "{n} sent data but is not a drive-state entry"
        );
    }
    t.data_out().to_vec()
}

/// The SET CD SPEED read speeds sent, in order.
fn cd_speeds(out: &[(&str, Vec<u8>, Vec<u8>)]) -> Vec<u16> {
    out.iter()
        .filter(|(n, ..)| *n == "SET CD SPEED")
        .map(|(_, c, _)| {
            assert_eq!(c[4..6], [0xFF, 0xFF], "write speed");
            u16::from_be_bytes([c[2], c[3]])
        })
        .collect()
}

/// The Read Retry Counts sent with MODE SELECT (10), in order.
fn retry_counts(out: &[(&str, Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    out.iter()
        .filter(|(n, ..)| *n == "MODE SELECT (10)")
        .map(|(_, _, d)| d[8 + 3])
        .collect()
}

/// The drive is back at its defaults.
fn at_defaults(sh: &SharedDrive) {
    let d = sh.get();
    assert_eq!(d.selected_read_speed(), None, "speed restored");
    assert_eq!(d.read_retry_count(), 0, "retry count restored");
}

fn speeds_of(store: &Path, lba: i64) -> Vec<u32> {
    let (mut rs, _) = SampleStore::open_read_only(store).unwrap();
    rs.samples(lba)
        .unwrap()
        .iter()
        .map(|s| s.source.speed_kbps)
        .collect()
}

#[test]
fn options_need_the_gate() {
    let base = ["read", "/dev/sr0", "--store", "s.dsm"];
    let with = |extra: &[&str]| {
        let mut v = s(&base);
        v.extend(s(extra));
        parse(&v)
    };
    for opts in [
        &["--drive-retries", "3"][..],
        &["--read-speed", "4x"],
        &["--retry-speed", "min"],
    ] {
        let e = with(opts).unwrap_err();
        assert!(e.contains("--allow-drive-state"), "{opts:?}: {e}");
    }
    let Ok(Some(OpticalCmd::Read(r))) = with(&[
        "--allow-drive-state",
        "--read-speed",
        "max",
        "--retry-speed=2.4x",
        "--drive-retries",
        "255",
    ]) else {
        panic!("did not parse");
    };
    assert_eq!(
        r.drive_state,
        allow(Some(SpeedArg::Max), Some(SpeedArg::Times(24)), Some(255))
    );
    // The gate alone changes nothing; bad values are refused.
    let Ok(Some(OpticalCmd::Read(r))) = with(&["--allow-drive-state"]) else {
        panic!("did not parse");
    };
    assert!(r.drive_state.allow && !r.drive_state.wants_changes());
    for bad in [
        &["--allow-drive-state", "--drive-retries", "256"][..],
        &["--allow-drive-state", "--read-speed", "fast"],
        &["--allow-drive-state=yes"],
    ] {
        assert!(with(bad).is_err(), "{bad:?}");
    }

    // read_with refuses ungated options before any I/O.
    let dir = TempDir::new("ds-gate");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![]);
    let mut t = in_process_shared(&sh);
    let mut a = args(&cue, dir.join("r.dsm"), allow(None, None, Some(9)));
    a.drive_state.allow = false;
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_ne!(d.code, 0);
    assert!(d.err.contains("--allow-drive-state"), "{}", d.err);
    assert!(t.sent().is_empty());
}

#[test]
fn without_options_nothing_is_sent() {
    let dir = TempDir::new("ds-none");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![]);
    let mut t = in_process_shared(&sh);
    let a = args(&cue, dir.join("r.dsm"), allow(None, None, None));
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    assert!(r.get("drive_state").is_none(), "{r}");
    assert!(r["passes"][0].get("forward_speed").is_none());
    assert!(allow_listed(&t).is_empty());
    assert!(!t.sent().contains(&"GET PERFORMANCE"));
}

#[test]
fn retry_speed_applies_only_to_retries() {
    let dir = TempDir::new("ds-retry-speed");
    let cue = cd(&dir);
    // LBAs 20 and 21 read only at 8x (1411 kB/s) or slower.
    let cond = || vec![slow_only(20..22, 1_411)];

    // Control: at the default (maximum) speed they fail.
    let sh = drive(&cue, None, cond());
    let mut t = in_process_shared(&sh);
    let a = args(
        &cue,
        dir.join("max.dsm"),
        allow(Some(SpeedArg::Max), None, None),
    );
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["unrecovered_ranges"], json!([[20, 22]]), "{r}");
    assert_eq!(
        r["drive_state"]["read_speed"],
        json!({"requested_kbps": 0, "accepted_kbps": 7056})
    );
    assert_eq!(r["drive_state"]["restored"], true);
    at_defaults(&sh);

    // --retry-speed 4x: forward reads at the maximum, retries at 4x.
    let sh = drive(&cue, None, cond());
    let mut t = in_process_shared(&sh);
    let store = dir.join("retry.dsm");
    let a = args(
        &cue,
        store.clone(),
        allow(Some(SpeedArg::Max), Some(SpeedArg::Times(40)), None),
    );
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["unrecovered_ranges"], json!([]), "{r}");
    let p = &r["passes"];
    assert_eq!(
        p[0]["forward_speed"],
        json!({"requested_kbps": 0, "accepted_kbps": 7056})
    );
    assert!(p[0].get("retry_speed").is_none(), "{r}");
    assert!(p[1].get("forward_speed").is_none(), "{r}");
    assert_eq!(
        p[1]["retry_speed"],
        json!({"requested_kbps": 706, "accepted_kbps": 706})
    );
    let ds = &r["drive_state"];
    assert_eq!(ds["speed_command"], "set-cd-speed");
    assert_eq!(ds["speed_before_kbps"], 7056);
    assert_eq!(ds["retry_speed"]["accepted_kbps"], 706);
    assert_eq!(ds["speed_after_restore_kbps"], 7056);
    assert_eq!(
        (&ds["speed_changed"], &ds["restored"]),
        (&json!(true), &json!(true))
    );
    // Samples carry the requested speed: forward reads 0 (maximum), retries 706.
    assert_eq!(speeds_of(&store, 0), vec![0]);
    assert_eq!(speeds_of(&store, 20), vec![0, 706]);
    // Maximum, 4x, then back to the default.
    assert_eq!(cd_speeds(&allow_listed(&t)), vec![0xFFFF, 706, 0xFFFF]);
    at_defaults(&sh);

    // --read-speed alone applies to retries too.
    let sh = drive(&cue, None, cond());
    let mut t = in_process_shared(&sh);
    let a = args(
        &cue,
        dir.join("slow.dsm"),
        allow(Some(SpeedArg::Min), None, None),
    );
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    let r = result(&d);
    assert_eq!(r["unrecovered_ranges"], json!([]), "{r}");
    assert_eq!(r["passes"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["drive_state"]["read_speed"]["requested_kbps"], 176);
    assert_eq!(r["drive_state"]["read_speed"]["accepted_kbps"], 706);
    assert_eq!(cd_speeds(&allow_listed(&t)), vec![176, 0xFFFF]);
    at_defaults(&sh);

    // The text output names what was set and the restore.
    let mut t = in_process_shared(&drive(&cue, None, cond()));
    let mut a = args(
        &cue,
        dir.join("text.dsm"),
        allow(Some(SpeedArg::Max), Some(SpeedArg::Kbps(700)), None),
    );
    a.json = false;
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    for want in [
        "Drive state",
        "Retry speed",
        "requested 700 kB/s",
        "Restored",
    ] {
        assert!(d.out.contains(want), "{want}: {}", d.out);
    }
}

#[test]
fn read_speed_on_dvd_uses_set_streaming() {
    let dir = TempDir::new("ds-dvd");
    let img = iso(&dir);
    let sh = drive(&img, Some(MediaKind::DvdRom), vec![]);
    let mut t = in_process_shared(&sh);
    let a = args(
        &img,
        dir.join("r.dsm"),
        allow(Some(SpeedArg::Times(20)), None, None),
    );
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    let ds = &r["drive_state"];
    assert_eq!(ds["speed_command"], "set-streaming");
    assert_eq!(ds["speed_before_kbps"], 22_160);
    assert_eq!(
        ds["read_speed"],
        json!({"requested_kbps": 2770, "accepted_kbps": 2770})
    );
    assert_eq!(ds["restored"], true);
    let out = allow_listed(&t);
    let streams: Vec<&Vec<u8>> = out
        .iter()
        .filter(|(n, ..)| *n == "SET STREAMING")
        .map(|(_, _, d)| d)
        .collect();
    assert_eq!(streams.len(), 2);
    // Type 0 descriptor over the disc: end LBA 63, 2770 kB in 1000 ms.
    let req = streams[0];
    assert_eq!(req[0], 0x00);
    assert_eq!(req[8..12], 63u32.to_be_bytes());
    assert_eq!(req[12..16], 2770u32.to_be_bytes());
    assert_eq!(req[16..20], 1000u32.to_be_bytes());
    // The restore: RDD = 1, everything else zero.
    assert_eq!(streams[1][0], 0x04);
    assert!(streams[1][1..].iter().all(|&b| b == 0));
    at_defaults(&sh);
}

#[test]
fn drive_retries_set_and_restored() {
    let dir = TempDir::new("ds-retries");
    let cue = cd(&dir);
    let cond = || vec![retries_only(30..31, 20)];

    // Control: with the default count (0) LBA 30 never reads.
    let mut t = in_process_shared(&drive(&cue, None, cond()));
    let a = args(&cue, dir.join("none.dsm"), allow(None, None, None));
    let r = result(&read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {}));
    assert_eq!(r["unrecovered_ranges"], json!([[30, 31]]), "{r}");

    let sh = drive(&cue, None, cond());
    let mut t = in_process_shared(&sh);
    let a = args(&cue, dir.join("r.dsm"), allow(None, None, Some(32)));
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["unrecovered_ranges"], json!([]), "{r}");
    let ds = &r["drive_state"];
    assert_eq!(ds["retry_count_before"], 0);
    assert_eq!(ds["retry_count_requested"], 32);
    assert_eq!(ds["retry_count_accepted"], 32);
    assert_eq!(ds["retry_count_after_restore"], 0);
    assert_eq!(ds["speed_changed"], false);
    assert_eq!(ds["restored"], true);
    let out = allow_listed(&t);
    assert_eq!(retry_counts(&out), vec![32, 0]);
    assert!(cd_speeds(&out).is_empty());
    at_defaults(&sh);
}

#[test]
fn sweep_drive_retries_apply_to_forward_reads_only() {
    let dir = TempDir::new("ds-sweep-retries");
    let cue = cd(&dir);
    // LBA 30 reads only with 20 drive retries or more.
    let sh = drive(&cue, None, vec![retries_only(30..31, 20)]);
    let mut t = in_process_shared(&sh);
    let ds = DriveStateArgs {
        sweep_retries: Some(0),
        ..allow(None, None, Some(32))
    };
    let a = args(&cue, dir.join("s.dsm"), ds);
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    // The forward read failed fast; the retry, at 32, read it.
    assert_eq!(r["unrecovered_ranges"], json!([]), "{r}");
    let ds = &r["drive_state"];
    assert_eq!(ds["sweep_retry_count"], 0);
    assert_eq!(ds["retry_count_requested"], 32);
    assert!(ds["retry_count_switches"].as_u64().unwrap() >= 1, "{ds}");
    assert_eq!(ds["retry_count_after_restore"], 0);
    assert_eq!(ds["restored"], true);
    let counts = retry_counts(&allow_listed(&t));
    // The drive was already at 0, so the sweep needed no change; 32 for
    // the retries, then the restore.
    assert_eq!(counts[0], 32, "{counts:?}");
    assert_eq!(counts.last(), Some(&0), "restored: {counts:?}");
    at_defaults(&sh);
    // Without --drive-retries the retries use the drive's own count.
    let sh = drive(&cue, None, vec![retries_only(30..31, 20)]);
    let mut t = in_process_shared(&sh);
    let ds = DriveStateArgs {
        sweep_retries: Some(0),
        ..allow(None, None, None)
    };
    let a = args(&cue, dir.join("s2.dsm"), ds);
    let r = result(&read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {}));
    assert!(r["drive_state"]["retry_count_requested"].is_null(), "{r}");
    at_defaults(&sh);
}

#[test]
fn restored_after_a_stop() {
    let dir = TempDir::new("ds-stop");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![]);
    let mut t = in_process_shared(&sh);
    let mut a = args(
        &cue,
        dir.join("r.dsm"),
        allow(Some(SpeedArg::Times(40)), None, Some(32)),
    );
    a.chunk = Some(8);
    // Polls: before pass 1, before chunk 1 (the speed is set), then stop.
    let polls = Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 2
    };
    let d = read_with(&mut t, &a, Some(65_536), &stop, &mut |_| {});
    assert_eq!(d.code, 130, "{}\n{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["interrupted"], true);
    let ds = &r["drive_state"];
    assert_eq!(ds["read_speed"]["accepted_kbps"], 706);
    assert_eq!(ds["restored"], true);
    let out = allow_listed(&t);
    assert_eq!(cd_speeds(&out), vec![706, 0xFFFF]);
    assert_eq!(retry_counts(&out), vec![32, 0]);
    at_defaults(&sh);
}

/// A drive that refuses every SET CD SPEED but the default.
struct RefusesSlowSpeeds(SharedDrive);

impl MmcDevice for RefusesSlowSpeeds {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.0.execute(cdb, buf)
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        if cdb[0] == 0xBB && cdb[2..4] != [0xFF, 0xFF] {
            return MmcReply::sense(0x05, 0x24, 0x00);
        }
        self.0.execute_out(cdb, data)
    }
}

#[test]
fn restored_after_a_refused_speed() {
    let dir = TempDir::new("ds-refused");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![slow_only(20..22, 1_411)]);
    let mut t = MockTransport::new().with_mmc(RefusesSlowSpeeds(sh.clone()));
    let a = args(
        &cue,
        dir.join("r.dsm"),
        allow(Some(SpeedArg::Max), Some(SpeedArg::Times(40)), Some(32)),
    );
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    // The retry pass cannot set its speed: the read stops, settings restored.
    assert_eq!(d.code, 1, "{}\n{}", d.out, d.err);
    assert!(d.err.contains("could not set the read speed"), "{}", d.err);
    let r = result(&d);
    assert!(r["stopped"].is_string(), "{r}");
    assert_eq!(r["drive_state"]["restored"], true, "{r}");
    let out = allow_listed(&t);
    assert_eq!(cd_speeds(&out), vec![0xFFFF, 706, 0xFFFF]);
    assert_eq!(retry_counts(&out), vec![32, 0]);
    at_defaults(&sh);
}

#[test]
fn restored_after_the_medium_is_removed() {
    let dir = TempDir::new("ds-removed");
    let cue = cd(&dir);
    // Never readable: pass 2 retries them.
    let sh = drive(&cue, None, vec![slow_only(20..22, 1)]);
    let mut t = in_process_shared(&sh);
    let a = args(
        &cue,
        dir.join("r.dsm"),
        allow(Some(SpeedArg::Times(40)), Some(SpeedArg::Min), Some(32)),
    );
    let sh2 = sh.clone();
    let mut ev = move |e: Event| {
        if let Event::PassStart { pass: 2, .. } = e {
            sh2.get_mut().take_medium();
        }
    };
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut ev);
    assert_eq!(d.code, 1, "{}\n{}", d.out, d.err);
    let r = result(&d);
    let ds = &r["drive_state"];
    // The speed went with the medium; the retry count is restored.
    assert_eq!(ds["restored"], true, "{r}");
    assert!(ds["notes"].to_string().contains("no medium"), "{ds}");
    assert_eq!(retry_counts(&allow_listed(&t)), vec![32, 0]);
    at_defaults(&sh);
}

#[test]
fn restore_survives_a_reset() {
    let dir = TempDir::new("ds-reset");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![slow_only(20..22, 1)]);
    let mut t = in_process_shared(&sh);
    let mut a = args(
        &cue,
        dir.join("r.dsm"),
        allow(Some(SpeedArg::Times(40)), None, Some(32)),
    );
    a.passes = 2;
    // A power cycle after the last pass: the restore's first command meets
    // POWER ON, RESET and is sent once more.
    let sh2 = sh.clone();
    let mut ev = move |e: Event| {
        if let Event::PassEnd(p) = &e {
            if p.pass == 2 {
                sh2.get_mut().power_cycle();
            }
        }
    };
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut ev);
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["drive_state"]["restored"], true, "{r}");
    let out = allow_listed(&t);
    assert_eq!(cd_speeds(&out), vec![706, 0xFFFF, 0xFFFF]);
    at_defaults(&sh);
}

#[test]
fn restore_failure_is_loud() {
    /// A drive that accepts the retry count but then refuses MODE SELECT.
    struct OneModeSelect(SharedDrive, u32);
    impl MmcDevice for OneModeSelect {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            self.0.execute(cdb, buf)
        }
        fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
            if cdb[0] == 0x55 {
                self.1 += 1;
                if self.1 > 1 {
                    return MmcReply::sense(0x05, 0x26, 0x00);
                }
            }
            self.0.execute_out(cdb, data)
        }
    }
    let dir = TempDir::new("ds-loud");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![]);
    let mut t = MockTransport::new().with_mmc(OneModeSelect(sh.clone(), 0));
    let mut a = args(&cue, dir.join("r.dsm"), allow(None, None, Some(32)));
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 1, "{}\n{}", d.out, d.err);
    assert!(d.err.contains("WARNING"), "{}", d.err);
    assert!(d.err.contains("NOT restored"), "{}", d.err);
    let r = result(&d);
    assert_eq!(r["drive_state"]["restored"], false);
    assert!(r["drive_state"]["restore_errors"][0]
        .as_str()
        .unwrap()
        .contains("read retry count"));
    assert_eq!(sh.get().read_retry_count(), 32, "the drive kept it");

    // The text output too.
    let sh = drive(&cue, None, vec![]);
    let mut t = MockTransport::new().with_mmc(OneModeSelect(sh.clone(), 0));
    a.json = false;
    a.store = dir.join("t.dsm");
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 1);
    assert!(d.out.contains("RESTORE FAILED"), "{}", d.out);
}

#[test]
fn restored_on_an_early_return() {
    let dir = TempDir::new("ds-early");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![]);
    let mut t = in_process_shared(&sh);
    // The store is a directory: refused after the retry count was set.
    let a = args(&cue, dir.path().to_path_buf(), allow(None, None, Some(32)));
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_ne!(d.code, 0);
    assert!(
        d.err.contains("the drive settings were restored"),
        "{}",
        d.err
    );
    assert_eq!(retry_counts(&allow_listed(&t)), vec![32, 0]);
    at_defaults(&sh);
}

#[test]
fn restored_on_a_panic() {
    let dir = TempDir::new("ds-panic");
    let cue = cd(&dir);
    let sh = drive(&cue, None, vec![]);
    let mut t = in_process_shared(&sh);
    let a = args(
        &cue,
        dir.join("r.dsm"),
        allow(Some(SpeedArg::Times(40)), None, Some(32)),
    );
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_with(&mut t, &a, Some(65_536), &|| false, &mut |e| {
            if let Event::Progress { .. } = e {
                panic!("a bug");
            }
        })
    }));
    assert!(r.is_err());
    let out = allow_listed(&t);
    assert_eq!(cd_speeds(&out), vec![706, 0xFFFF]);
    assert_eq!(retry_counts(&out), vec![32, 0]);
    at_defaults(&sh);
}

#[test]
fn project_records_the_settings() {
    let dir = TempDir::new("ds-project");
    let cue = cd(&dir);
    let proj = dir.join("cd.dsr");
    let sh = drive(&cue, None, vec![slow_only(20..22, 1_411)]);
    let mut t = in_process_shared(&sh);
    let mut a = args(
        &cue,
        proj.clone(),
        allow(Some(SpeedArg::Max), Some(SpeedArg::Times(40)), Some(32)),
    );
    a.project = Some(proj.clone());
    let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    assert_eq!(result(&d)["drive_state"]["restored"], true);
    allow_listed(&t);
    at_defaults(&sh);

    let info = crate::dsr::run(&s(&["info", proj.to_str().unwrap(), "--json"]));
    assert_eq!(info.code, 0, "{}", info.err);
    let v: Value = serde_json::from_str(&info.out).unwrap();
    let ps = v["result"]["manifest"]["passes"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(ps.len(), 2, "{ps:?}");
    let s1 = &ps[0]["settings"];
    assert_eq!(s1["speed_requested_kbps"], 0);
    assert_eq!(s1["speed_accepted_kbps"], 7056);
    assert_eq!(s1["drive_retry_count"], 32);
    assert_eq!(s1["drive_retry_count_set"], true);
    assert!(s1.get("retry_speed_requested_kbps").is_none(), "{s1}");
    let s2 = &ps[1]["settings"];
    assert_eq!(s2["speed_requested_kbps"], 706);
    assert_eq!(s2["retry_speed_requested_kbps"], 706);
    assert_eq!(s2["retry_speed_accepted_kbps"], 706);
    assert_eq!(s2["drive_retry_count"], 32);

    let events = fs::read_to_string(proj.join("events.jsonl")).unwrap();
    let ds: Vec<Value> = events
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["event"] == "drive-state")
        .collect();
    assert_eq!(ds.len(), 1, "{events}");
    assert_eq!(ds[0]["data"]["restored"], true);
    assert_eq!(ds[0]["data"]["retry_count_requested"], 32);
}
