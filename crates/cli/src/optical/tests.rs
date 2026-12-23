// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests of `optical identify/read/merge` against the simulated drive.
//!
//! Provenance: our own tests; generated data only.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::{BitOrder, SECTOR_SIZE};
use drivesalvage_image::{BlockStatus, Mapfile};
use drivesalvage_merge::SampleStore;
use drivesalvage_transport::allow_mmc::MMC_ALLOW_LIST;
use drivesalvage_transport::mock::MockTransport;
use serde_json::Value;

use super::sim::{Damage, Disc, SimDrive};
use super::*;
use crate::testutil::TempDir;

const READ_OPCODES: [u8; 3] = [0x28, 0xa8, 0xbe];

fn read_args(store: &Path) -> ReadArgs {
    ReadArgs {
        device: PathBuf::from("/dev/sr0"),
        store: store.to_path_buf(),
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
        drive_state: Default::default(),
        // These tests pin the reads of each pass: no skipping (skip_tests.rs).
        strategy: ReadStrategy {
            no_skip: true,
            ..Default::default()
        },
    }
}

fn merge_args(dir: &TempDir, store: &Path, tag: &str) -> MergeArgs {
    MergeArgs {
        store: store.to_path_buf(),
        out: dir.join(&format!("{tag}.img")),
        map: dir.join(&format!("{tag}.map")),
        report: Some(dir.join(&format!("{tag}.jsonl"))),
        user_data: false,
        range: None,
        no_address_check: false,
        agree: None,
        json: true,
    }
}

/// Runs `optical read` on a mock transport over `sim`; returns the outcome, the
/// parsed JSON and the transport.
fn read(sim: SimDrive, a: &ReadArgs, stop: &dyn Fn() -> bool) -> (Done, Value, MockTransport) {
    let mut t = MockTransport::new().with_mmc(sim);
    let d = read_with(&mut t, a, Some(65_536), stop, &mut |_| {});
    let v = serde_json::from_str(&d.out).unwrap_or(Value::Null);
    (d, v, t)
}

fn never() -> bool {
    false
}

/// Every command that reached the transport is on the MMC allow-list.
fn assert_allow_listed(t: &MockTransport) {
    let names: BTreeSet<&str> = MMC_ALLOW_LIST.iter().map(|e| e.name).collect();
    for n in t.sent() {
        assert!(names.contains(n), "{n} is not an MMC allow-list entry");
    }
}

/// Per-sector mapfile status characters.
fn statuses(map: &Path, sector: u64) -> Vec<char> {
    let m = Mapfile::parse(&fs::read_to_string(map).unwrap()).unwrap();
    let mut out = Vec::new();
    for b in &m.blocks {
        assert_eq!(b.pos % sector, 0);
        assert_eq!(b.size % sector, 0);
        for _ in 0..b.size / sector {
            out.push(b.status.as_char());
        }
    }
    out
}

fn pass_numbers(v: &Value) -> Vec<u64> {
    v["result"]["passes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pass"].as_u64().unwrap())
        .collect()
}

#[test]
fn parses_arguments() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        parse(&s(&["identify", "/dev/sr0", "--json"])),
        Ok(Some(OpticalCmd::Identify(IdentifyArgs {
            device: "/dev/sr0".into(),
            json: true,
            timeout_s: DEFAULT_TIMEOUT_S,
        })))
    );
    let Ok(Some(OpticalCmd::Read(r))) = parse(&s(&[
        "read",
        "/dev/sg1",
        "--store",
        "s.dsm",
        "--mode=cooked",
        "--range",
        "337600..=337719",
        "--passes",
        "5",
        "--reverse-retries",
        "--c2-order",
        "lsb",
        "--c2-shift",
        "-3",
        "--chunk",
        "32",
    ])) else {
        panic!("read did not parse");
    };
    assert_eq!(r.mode, ModeArg::Cooked);
    assert_eq!(r.range, Some(337_600..337_720));
    assert_eq!((r.passes, r.reverse_retries, r.chunk), (5, true, Some(32)));
    assert_eq!((r.c2_order, r.c2_shift), (BitOrder::LsbFirst, -3));
    let Ok(Some(OpticalCmd::Merge(m))) = parse(&s(&[
        "merge",
        "--store",
        "s",
        "-o",
        "i",
        "--map",
        "m",
        "--user-data",
    ])) else {
        panic!("merge did not parse");
    };
    assert!(m.user_data && m.report.is_none());

    assert_eq!(parse_range("-150..0"), Ok(-150..0));
    assert_eq!(parse_range("10..20"), Ok(10..20));
    for bad in ["5..5", "7..=5", "x", "1-2", "..4"] {
        assert!(parse_range(bad).is_err(), "{bad}");
    }
    for bad in [
        &["read", "/dev/sr0"][..],
        &["read", "--store", "s"],
        &["read", "/dev/sr0", "--store", "s", "--no-c2", "--c2-block"],
        &["read", "/dev/sr0", "--store", "s", "--mode", "fast"],
        &["read", "/dev/sr0", "--store", "s", "--passes", "0"],
        &["identify", "/dev/sr0", "--store", "s"],
        &["identify", "/dev/sr0", "/dev/sr1"],
        &["merge", "--store", "s", "--map", "m"],
        &["merge", "--store", "s", "-o", "i", "--map", "m", "/dev/sr0"],
        &["eject", "/dev/sr0"],
        &[],
    ] {
        assert!(parse(&s(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(parse(&s(&["--help"])), Ok(None));
    assert_eq!(run(&s(&["read"])).code, 2);
    assert!(crate::args::HELP.contains("optical read"));
}

#[test]
fn identify_reports_cd_and_dvd_without_reading_sectors() {
    let cd = SimDrive::new(Disc::cd(300, 1));
    let log = cd.log.clone();
    let mut t = MockTransport::new().with_mmc(cd);
    let a = IdentifyArgs {
        device: "/dev/sr0".into(),
        json: false,
        timeout_s: 30,
    };
    let d = identify_with(&mut t, &a);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    for want in [
        "SIMVEND SIM-BD 1234",
        "SIM00042",
        "CD-ROM (0008h)",
        "C2 pointers yes",
        "300 blocks of 2048 bytes",
        "Track 1",
        "LBA 0..300 (300 sectors), data",
        "Session 1",
        "raw READ CD",
    ] {
        assert!(d.out.contains(want), "missing {want:?} in\n{}", d.out);
    }
    assert!(log
        .borrow()
        .opcodes()
        .iter()
        .all(|o| !READ_OPCODES.contains(o)));
    assert!(log.borrow().opcodes().contains(&0x43));
    assert_allow_listed(&t);

    let dvd = SimDrive::new(Disc::dvd(500, 2));
    let log = dvd.log.clone();
    let mut t = MockTransport::new().with_mmc(dvd);
    let d = identify_with(&mut t, &IdentifyArgs { json: true, ..a });
    assert_eq!(d.code, 0, "{}", d.err);
    let v: Value = serde_json::from_str(&d.out).unwrap();
    let r = &v["result"];
    assert_eq!(r["summary"]["auto_read_method"], "cooked");
    assert_eq!(r["capacity"]["last_lba"], 499);
    assert_eq!(r["configuration"]["current_profile"], 0x11);
    assert_eq!(r["serial"], "SIM00042");
    // No raw TOC on DVD, and no sector reads.
    let ops = log.borrow().opcodes();
    assert!(ops.iter().all(|o| !READ_OPCODES.contains(o)));
    assert!(!log
        .borrow()
        .cdbs
        .iter()
        .any(|c| c[0] == 0x43 && c[2] & 0x0f == 2));
}

#[test]
fn identify_without_disc_and_non_mmc_device() {
    let mut sim = SimDrive::new(Disc::cd(10, 1));
    sim.ready = false;
    let mut t = MockTransport::new().with_mmc(sim);
    let a = IdentifyArgs {
        device: "/dev/sr0".into(),
        json: false,
        timeout_s: 30,
    };
    let d = identify_with(&mut t, &a);
    assert_eq!(d.code, 0, "{}", d.err);
    assert!(d.out.contains("not ready (sense 2h/3ah/00h"), "{}", d.out);

    // A disk (type 00h): only INQUIRY is ever sent.
    let mut sim = SimDrive::new(Disc::cd(10, 1));
    sim.device_type = 0x00;
    let log = sim.log.clone();
    let mut t = MockTransport::new().with_mmc(sim);
    let d = identify_with(&mut t, &a);
    assert_eq!(d.code, 1);
    assert!(d.err.contains("not 05h"), "{}", d.err);
    assert_eq!(log.borrow().opcodes(), vec![0x12]);
    let dir = TempDir::new("opt-nonmmc");
    let mut sim = SimDrive::new(Disc::cd(10, 1));
    sim.device_type = 0x00;
    let (d, _, _) = read(sim, &read_args(&dir.join("s.dsm")), &never);
    assert_eq!(d.code, 1);
    assert!(!dir.join("s.dsm").exists());
}

#[test]
fn raw_cd_read_and_merge_recover_what_can_be_recovered() {
    let disc = Disc::cd(160, 7)
        .with([10], Damage::Light)
        .with([50], Damage::Smeared)
        .with([70, 71], Damage::Hard)
        .with([90], Damage::Flaky(2))
        .with([120], Damage::Garbage);
    let dir = TempDir::new("opt-raw");
    let store = dir.join("cd.dsm");
    let sim = SimDrive::new(disc.clone());
    let log = sim.log.clone();
    let (d, v, t) = read(sim, &read_args(&store), &never);
    assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
    let r = &v["result"];
    assert_eq!(r["method"], "read-cd-raw-c2");
    assert_eq!(r["sector_size"], 2352);
    assert_eq!(r["sectors"], 160);
    assert_eq!(r["recovered"], 157, "{r}");
    assert_eq!(r["untried"], 0);
    assert_eq!(
        r["unrecovered_ranges"],
        serde_json::json!([[70, 72], [120, 121]])
    );
    assert_eq!(pass_numbers(&v), vec![1, 2, 3]);
    {
        let log = log.borrow();
        // Only READ CD (raw, with C2) reads; never READ (10) on a raw run.
        assert!(log.opcodes().iter().all(|&o| o != 0x28 && o != 0xa8));
        // The smeared sector needed a second read; the light one only one.
        assert!(log.reads[&50] >= 2);
        assert_eq!(log.reads[&10], 1);
        // Hard sectors are retried once per pass after the forward pass.
        assert_eq!(log.reads[&70], 4);
        // Retry passes are single-sector.
        let reads = log.reads();
        let fwd = reads.iter().position(|&(_, n)| n > 1).unwrap();
        assert!(fwd < 2);
        assert!(reads.iter().rev().take(6).all(|&(_, n)| n == 1));
    }
    assert_allow_listed(&t);

    // Merge: raw image.
    let m = merge_args(&dir, &store, "raw");
    let d = merge(&m);
    assert_eq!(d.code, 0, "{}", d.err);
    let mv: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(mv["summary"]["sectors"], 160);
    assert_eq!(mv["first_lba"], 0);
    let img = fs::read(&m.out).unwrap();
    assert_eq!(img.len(), 160 * SECTOR_SIZE);
    let st = statuses(&m.map, SECTOR_SIZE as u64);
    assert_eq!(st.len(), 160);
    for (lba, c) in st.iter().enumerate() {
        let bad = [70, 71, 120].contains(&lba);
        assert_eq!(*c, if bad { '-' } else { '+' }, "LBA {lba}");
        if !bad {
            assert_eq!(
                &img[lba * SECTOR_SIZE..(lba + 1) * SECTOR_SIZE],
                disc.sectors[lba].as_slice(),
                "LBA {lba}"
            );
        }
    }
    let report = fs::read_to_string(m.report.as_ref().unwrap()).unwrap();
    assert_eq!(report.lines().count(), 160);

    // Merge: user data, usable by `disc files`.
    let mut u = merge_args(&dir, &store, "user");
    u.user_data = true;
    u.report = None;
    let d = merge(&u);
    assert_eq!(d.code, 0, "{}", d.err);
    let img = fs::read(&u.out).unwrap();
    assert_eq!(img.len(), 160 * 2048);
    let st = statuses(&u.map, 2048);
    for (lba, c) in st.iter().enumerate() {
        if *c == '+' {
            assert_eq!(
                &img[lba * 2048..(lba + 1) * 2048],
                disc.user(lba as i64).as_slice()
            );
        } else {
            assert!([70, 71, 120].contains(&lba));
        }
    }

    // Outputs are never overwritten, and the store is not changed by merging.
    let before = fs::read(&store).unwrap();
    let d = merge(&merge_args(&dir, &store, "raw"));
    assert_eq!(d.code, 1);
    assert!(d.err.contains("exist"), "{}", d.err);
    assert_eq!(fs::read(&store).unwrap(), before);
}

#[test]
fn raw_read_with_block_error_byte_and_lsb_c2() {
    for (block, order) in [(true, BitOrder::MsbFirst), (false, BitOrder::LsbFirst)] {
        let disc = Disc::cd(48, 3)
            .with([5], Damage::Light)
            .with([20], Damage::Smeared);
        let dir = TempDir::new("opt-c2");
        let store = dir.join("s.dsm");
        let mut sim = SimDrive::new(disc.clone());
        sim.c2_order = order;
        let mut a = read_args(&store);
        a.c2_block = block;
        a.c2_order = order;
        a.mode = ModeArg::Raw;
        let (d, v, _) = read(sim, &a, &never);
        assert_eq!(d.code, 0, "{}", d.err);
        assert_eq!(v["result"]["recovered"], 48, "{v}");
        let method = v["result"]["method"].as_str().unwrap();
        if block {
            assert_eq!(method, "read-cd-raw-c2b");
        } else {
            assert_eq!(method, "read-cd-raw-c2(lsb,+0)");
        }
        let m = merge_args(&dir, &store, "m");
        assert_eq!(merge(&m).code, 0);
        let img = fs::read(&m.out).unwrap();
        for lba in 0..48 {
            assert_eq!(
                &img[lba * SECTOR_SIZE..(lba + 1) * SECTOR_SIZE],
                disc.sectors[lba].as_slice()
            );
        }
    }
}

/// A USB bridge that cuts every one-sector READ CD with C2 error flags
/// (2646 bytes) short, as one in front of a Panasonic UJ272 did; two
/// sectors, or the C2 and block error layout (2648 bytes), read fine.
struct C2Bridge(SimDrive);

impl drivesalvage_transport::mock::MmcDevice for C2Bridge {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> drivesalvage_transport::mock::MmcReply {
        if cdb[0] == 0xbe && buf.len() == 2646 {
            return drivesalvage_transport::mock::MmcReply::Good { transferred: 598 };
        }
        self.0.execute(cdb, buf)
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> drivesalvage_transport::mock::MmcReply {
        self.0.execute_out(cdb, data)
    }
}

#[test]
fn one_sector_c2_reads_cut_short_switch_to_the_block_error_layout() {
    let disc = Disc::cd(48, 3).with([20], Damage::Smeared);
    let dir = TempDir::new("opt-c2bridge");
    let mut a = read_args(&dir.join("plain.dsm"));
    a.mode = ModeArg::Raw;
    let (d, plain, _) = read(SimDrive::new(disc.clone()), &a, &never);
    assert_eq!(d.code, 0, "{}", d.err);
    assert!(
        plain["result"].get("c2_block_fallback").is_none(),
        "{plain}"
    );

    a.store = dir.join("bridge.dsm");
    let mut t = MockTransport::new().with_mmc(C2Bridge(SimDrive::new(disc.clone())));
    let d = read_with(&mut t, &a, Some(65_536), &never, &mut |_| {});
    let v: Value = serde_json::from_str(&d.out).unwrap();
    // The chunk with the smeared sector fails, its sectors are read one at a
    // time, and they read once the layout has switched.
    assert_eq!(
        v["result"]["recovered"], plain["result"]["recovered"],
        "{v}"
    );
    assert_eq!(v["result"]["c2_block_fallback"], true, "{v}");
    assert_allow_listed(&t);
}

#[test]
fn cooked_dvd_read_with_reverse_retries() {
    let disc = Disc::dvd(256, 11)
        .with(100..103, Damage::Hard)
        .with([150], Damage::Smeared)
        .with([200], Damage::Flaky(3));
    let dir = TempDir::new("opt-dvd");
    let store = dir.join("dvd.dsm");
    let sim = SimDrive::new(disc.clone());
    let log = sim.log.clone();
    let mut a = read_args(&store);
    a.reverse_retries = true;
    let (d, v, t) = read(sim, &a, &never);
    assert_eq!(d.code, 0, "{}", d.err);
    let r = &v["result"];
    assert_eq!(r["method"], "read10");
    assert_eq!(r["recovered"], 252, "{r}");
    assert_eq!(
        r["unrecovered_ranges"],
        serde_json::json!([[100, 103], [150, 151]])
    );
    assert_eq!(pass_numbers(&v), vec![1, 2, 3]);
    let passes = SampleStore::open_read_only(&store).unwrap().0.passes();
    assert_eq!(passes.into_iter().collect::<Vec<_>>(), vec![1, 2, 3]);
    {
        let log = log.borrow();
        assert!(
            log.opcodes().iter().all(|&o| o != 0xbe),
            "no READ CD on DVD"
        );
        // Forward chunks all have one size (DEFAULT_CHUNK, or less when the
        // transfer limit caps it), a multiple of 16, and are aligned to it.
        let multi: Vec<(i64, u32)> = log.reads().into_iter().filter(|&(_, n)| n > 1).collect();
        let chunk = multi[0].1;
        assert!(
            chunk <= DEFAULT_CHUNK && chunk.is_multiple_of(16),
            "{chunk}"
        );
        for (lba, n) in multi {
            assert_eq!((lba % i64::from(chunk), n), (0, chunk));
        }
        // Passes 2 and 3: single sectors, last LBA first.
        let singles: Vec<i64> = log
            .reads()
            .into_iter()
            .filter(|&(_, n)| n == 1)
            .map(|(l, _)| l)
            .collect();
        let tail = &singles[singles.len() - 10..];
        assert_eq!(tail, &[200, 150, 102, 101, 100, 200, 150, 102, 101, 100]);
        assert_eq!(log.reads[&200], 4);
    }
    assert_allow_listed(&t);

    let m = merge_args(&dir, &store, "dvd");
    let d = merge(&m);
    assert_eq!(d.code, 0, "{}", d.err);
    let img = fs::read(&m.out).unwrap();
    let st = statuses(&m.map, 2048);
    assert_eq!(st.len(), 256);
    for (lba, c) in st.iter().enumerate() {
        let bad = (100..103).contains(&lba) || lba == 150;
        assert_eq!(*c, if bad { '-' } else { '+' }, "LBA {lba}");
        if !bad {
            assert_eq!(
                &img[lba * 2048..(lba + 1) * 2048],
                disc.sectors[lba].as_slice()
            );
        } else {
            assert!(img[lba * 2048..(lba + 1) * 2048].iter().all(|&b| b == 0));
        }
    }
    // --range picks a window; image byte 0 is its first LBA.
    let mut w = merge_args(&dir, &store, "win");
    w.range = Some(96..112);
    let d = merge(&w);
    assert_eq!(d.code, 0, "{}", d.err);
    let img = fs::read(&w.out).unwrap();
    assert_eq!(img.len(), 16 * 2048);
    assert_eq!(&img[..2048], disc.sectors[96].as_slice());
    assert_eq!(
        statuses(&w.map, 2048).iter().collect::<String>(),
        "++++---+++++++++"
    );
}

#[test]
fn interrupted_read_resumes_with_new_pass_numbers() {
    let disc = Disc::dvd(128, 5)
        .with([40], Damage::Hard)
        .with([80], Damage::Flaky(2));
    let dir = TempDir::new("opt-resume");
    let store = dir.join("r.dsm");
    // Stop after two forward chunks.
    let polls = Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 3
    };
    let (d, v, _) = read(SimDrive::new(disc.clone()), &read_args(&store), &stop);
    assert_eq!(d.code, 130, "{}", d.err);
    assert!(d.err.contains("resume"));
    let r = &v["result"];
    assert_eq!(r["interrupted"], true);
    assert_eq!(r["recovered"], 32);
    assert_eq!(r["untried"], 96);
    assert_eq!(pass_numbers(&v), vec![1]);

    let (d, v, _) = read(SimDrive::new(disc.clone()), &read_args(&store), &never);
    assert_eq!(d.code, 0, "{}", d.err);
    let r = &v["result"];
    assert_eq!(r["recovered_before"], 32);
    assert_eq!(r["recovered"], 127);
    assert_eq!(r["unrecovered_ranges"], serde_json::json!([[40, 41]]));
    assert_eq!(pass_numbers(&v), vec![2, 3, 4]);

    // A third run only retries what is still bad, under a new pass number.
    let sim = SimDrive::new(disc.clone());
    let log = sim.log.clone();
    let mut a = read_args(&store);
    a.passes = 1;
    let (d, v, _) = read(sim, &a, &never);
    assert_eq!(d.code, 0, "{}", d.err);
    assert_eq!(pass_numbers(&v), vec![5]);
    assert_eq!(log.borrow().reads(), vec![(40, 1)]);

    let m = merge_args(&dir, &store, "r");
    assert_eq!(merge(&m).code, 0);
    let img = fs::read(&m.out).unwrap();
    let st = statuses(&m.map, 2048);
    for lba in 0..128 {
        assert_eq!(st[lba], if lba == 40 { '-' } else { '+' });
        if lba != 40 {
            assert_eq!(
                &img[lba * 2048..(lba + 1) * 2048],
                disc.sectors[lba].as_slice()
            );
        }
    }

    // --max-samples: LBA 40 has 4 samples by now (passes 2-5; the failed chunk
    // of pass 2 is not a sample), so nothing is left to do.
    let sim = SimDrive::new(disc);
    let log = sim.log.clone();
    let mut a = read_args(&store);
    a.max_samples = Some(4);
    let (d, v, _) = read(sim, &a, &never);
    assert_eq!(d.code, 0, "{}", d.err);
    assert!(pass_numbers(&v).is_empty());
    assert!(log.borrow().reads().is_empty());
}

#[test]
fn refusals_happen_before_any_sector_read() {
    let dir = TempDir::new("opt-refuse");
    let store = dir.join("s.dsm");

    // Raw (READ CD) on a DVD.
    let sim = SimDrive::new(Disc::dvd(64, 1));
    let log = sim.log.clone();
    let mut a = read_args(&store);
    a.mode = ModeArg::Raw;
    let (d, _, _) = read(sim, &a, &never);
    assert_eq!(d.code, 1);
    assert!(d.err.contains("--mode cooked"), "{}", d.err);
    assert!(log
        .borrow()
        .opcodes()
        .iter()
        .all(|o| !READ_OPCODES.contains(o)));
    assert!(!store.exists());

    // RC (read continuous) set: cooked data cannot be trusted.
    let mut sim = SimDrive::new(Disc::dvd(64, 1));
    sim.rc = true;
    let log = sim.log.clone();
    let (d, _, _) = read(sim, &read_args(&store), &never);
    assert_eq!(d.code, 1);
    assert!(d.err.contains("RC"), "{}", d.err);
    assert!(log
        .borrow()
        .opcodes()
        .iter()
        .all(|o| !READ_OPCODES.contains(o)));

    // No disc.
    let mut sim = SimDrive::new(Disc::cd(64, 1));
    sim.ready = false;
    let (d, _, _) = read(sim, &read_args(&store), &never);
    assert_eq!(d.code, 1);
    assert!(d.err.contains("no readable medium"), "{}", d.err);

    // A store of the other sector size.
    let (d, _, _) = read(SimDrive::new(Disc::dvd(32, 1)), &read_args(&store), &never);
    assert_eq!(d.code, 0, "{}", d.err);
    let (d, _, _) = read(SimDrive::new(Disc::cd(32, 1)), &read_args(&store), &never);
    assert_eq!(d.code, 1);
    assert!(d.err.contains("store"), "{}", d.err);

    // CD without C2 support: raw reads without C2, still verified by EDC/ECC.
    let mut sim = SimDrive::new(Disc::cd(32, 1).with([3], Damage::Flaky(1)));
    sim.c2 = false;
    let (d, v, _) = read(sim, &read_args(&dir.join("noc2.dsm")), &never);
    assert_eq!(d.code, 0, "{}", d.err);
    assert_eq!(v["result"]["method"], "read-cd-raw");
    assert_eq!(v["result"]["recovered"], 32);
    assert!(v["warnings"][0].as_str().unwrap().contains("C2"));
}

#[test]
fn plan_caps_the_chunk_to_the_transfer_limit() {
    let sim = SimDrive::new(Disc::cd(64, 1));
    let mut t = MockTransport::new().with_mmc(sim);
    let r = probe::probe(&mut t).unwrap();
    let mut a = read_args(Path::new("unused"));
    a.chunk = Some(64);
    let (cfg, warnings) = plan_read(&r, &a, Some(65_536)).unwrap();
    // 2352 + 294 bytes per sector: 24 fit in 64 KiB.
    assert_eq!(cfg.chunk, 24);
    assert!(warnings.iter().any(|w| w.contains("--chunk 64")));
    a.chunk = None;
    let (cfg, _) = plan_read(&r, &a, None).unwrap();
    assert_eq!(cfg.chunk, 12);
    assert_eq!(cfg.range, 0..64);
    assert_eq!(cfg.drive, "SIMVEND SIM-BD 1234 1.00 SN:SIM00042");
    assert!(BlockStatus::Finished.as_char() == '+');
}

#[test]
fn agreeing_clean_audio_reads_are_confirmed_and_not_reread() {
    // Audio cannot be checked: two identical reads without C2 errors confirm
    // a sector (the default --agree 2). Smeared sectors (every read C2
    // flagged) and garbage (clean but different on every read) never agree.
    let disc = Disc::audio(40, 3)
        .with([10], Damage::Smeared)
        .with([20], Damage::Garbage);
    let run = |agree: Option<u32>| {
        let dir = TempDir::new("opt-agree");
        let store = dir.join("cd.dsm");
        let sim = SimDrive::new(disc.clone());
        let log = sim.log.clone();
        let mut a = read_args(&store);
        a.strategy.agree = agree;
        let (d, v, _) = read(sim, &a, &never);
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let reads = log.borrow().reads.clone();
        (v, reads, dir, store)
    };
    let (v, reads, dir, store) = run(None);
    let r = &v["result"];
    assert_eq!(r["recovered"], 38, "{r}");
    assert_eq!(
        r["unrecovered_ranges"],
        serde_json::json!([[10, 11], [20, 21]])
    );
    // Forward pass and one retry pass; confirmed sectors are then left alone.
    assert_eq!(reads[&5], 2);
    assert!(reads[&10] > 2 && reads[&20] > 2);
    // optical merge applies the same rule, and says so.
    let m = merge_args(&dir, &store, "agree");
    let d = merge(&m);
    let mv: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(mv["summary"]["agreed"], 38, "{mv}");
    let off = merge(&MergeArgs {
        agree: Some(0),
        ..merge_args(&dir, &store, "off")
    });
    let ov: Value = serde_json::from_str(&off.out).unwrap();
    assert_eq!(ov["summary"]["agreed"], 0, "{ov}");
    assert_eq!(ov["summary"]["best_guess"], 40, "{ov}");
    // --agree 0: the old behaviour, every pass re-reads everything.
    let (v, reads, ..) = run(Some(0));
    assert_eq!(v["result"]["recovered"], 0);
    assert!(reads[&5] > 2);
}

mod recordable {
    //! `optical identify` on recordable media from the writable virtual
    //! recorder: a blank CD-R, and an Enhanced CD (audio session, data
    //! session) whose first session's last track must end at its lead-out.
    use super::*;
    use drivesalvage_burn::plan::{CloseMode, Options};
    use drivesalvage_burn::program::{Program, ProgramData, ProgramTrack, TrackKind};
    use drivesalvage_core::Policy;
    use drivesalvage_vdrive::recorder::{BlankMedia, SharedRecorder, VirtualRecorder};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    struct Gen;
    impl ProgramData for Gen {
        fn block(
            &mut self,
            track: usize,
            rel: i64,
            out: &mut [u8],
        ) -> Result<(), drivesalvage_burn::Error> {
            for (i, b) in out.iter_mut().enumerate() {
                *b = (rel as usize * 7 + i * 13 + track * 101) as u8;
            }
            Ok(())
        }
    }

    fn args() -> IdentifyArgs {
        IdentifyArgs {
            device: "/dev/sr0".into(),
            json: false,
            timeout_s: 30,
        }
    }

    #[test]
    fn a_blank_cd_r_shows_its_capacity_and_no_failed_steps() {
        let r = SharedRecorder::new(VirtualRecorder::with_blank(BlankMedia::CdR));
        let mut t = r.transport();
        let d = identify_with(&mut t, &args());
        // The recorder has no page 01h; nothing else may fail.
        assert!(!d.out.contains("Failed step:          READ"), "{}", d.out);
        assert!(!d.out.contains("Capacity:"), "{}", d.out);
        for want in [
            "blank, 0 sessions",
            "last possible lead-out at LBA",
            "97m26s66f (CMC Magnetics)",
            "dye: short strategy",
        ] {
            assert!(d.out.contains(want), "missing {want:?} in\n{}", d.out);
        }
        let j = identify_with(
            &mut t,
            &IdentifyArgs {
                json: true,
                ..args()
            },
        );
        let v: Value = serde_json::from_str(&j.out).unwrap();
        assert!(v["result"]["errors"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["step"] == "MODE SENSE page 01h"));
        assert!(v["result"]["skipped"].as_array().unwrap().len() >= 3);
        assert!(v["result"]["atip"]["leadout_start_lba"].as_i64().unwrap() > 300_000);
    }

    #[test]
    fn a_sessions_last_track_ends_at_the_session_lead_out() {
        let r = SharedRecorder::new(VirtualRecorder::with_blank(BlankMedia::CdR));
        let mut t = r.transport();
        let audio = |n| ProgramTrack {
            kind: TrackKind::Audio,
            ..ProgramTrack::data(n, 400)
        };
        let p = Program {
            tracks: vec![audio(1), audio(2)],
            ..Program::default()
        };
        let o = Options {
            close: CloseMode::Multisession,
            poll: Duration::ZERO,
            max_polls: 50,
            ..Options::default()
        };
        let stop = AtomicBool::new(false);
        let out = drivesalvage_burn::exec::burn(
            &mut t,
            Policy::WriteMedium,
            &p,
            &mut Gen,
            &o,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert!(out.completed);
        let nwa = drivesalvage_burn::probe::probe(&mut t)
            .unwrap()
            .next_writable
            .unwrap();
        let o2 = Options {
            append_at: Some(nwa),
            ..o
        };
        let data = Program::single_data(400, "x");
        let out2 = drivesalvage_burn::exec::burn(
            &mut t,
            Policy::WriteMedium,
            &data,
            &mut Gen,
            &o2,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert!(out2.completed, "{out2:#?}");
        let d = identify_with(&mut t, &args());
        let t2 = out.tracks[1].start;
        assert!(
            d.out
                .contains(&format!("LBA {t2}..{} (400 sectors), audio", t2 + 400)),
            "{}",
            d.out
        );
        assert!(
            d.out.contains("appendable, 2 sessions, next session open"),
            "{}",
            d.out
        );
    }
}
