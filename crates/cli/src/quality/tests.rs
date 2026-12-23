// SPDX-License-Identifier: GPL-3.0-or-later
//! `quality` against the virtual drives: an audio CD with C2-flagged and
//! unreadable sectors, and a DVD with an unreadable and a slow region.
//!
//! Provenance: our own tests; generated data only.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::rc::Rc;
use std::time::Duration;

use drivesalvage_transport::allow_mmc::MMC_ALLOW_LIST;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_vdrive::audio::{AudioCdSpec, AudioDrive, Fault, FaultKind};
use drivesalvage_vdrive::{
    ConditionalSector, DriveConfig, DriveStateModel, MediaKind, Medium, SharedDrive, VirtualDrive,
};
use serde_json::Value;

use super::*;
use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn args(v: &[&str]) -> QualityArgs {
    let mut all = s(&["/dev/sr9"]);
    all.extend(s(v));
    parse(&all).unwrap().unwrap()
}

/// One millisecond per call.
struct Tick(Duration);
impl Clock for Tick {
    fn now(&mut self) -> Duration {
        self.0 += Duration::from_millis(1);
        self.0
    }
}

/// Time that the drive model advances.
struct Shared(Rc<Cell<Duration>>);
impl Clock for Shared {
    fn now(&mut self) -> Duration {
        self.0.get()
    }
}

fn never() -> bool {
    false
}

fn allow_listed(t: &MockTransport) {
    let names: BTreeSet<&str> = MMC_ALLOW_LIST.iter().map(|e| e.name).collect();
    for n in t.sent() {
        assert!(names.contains(n), "{n} is not on the MMC allow-list");
    }
}

#[test]
fn parses_arguments() {
    let a = args(&["--json", "--zones", "10", "--method=c2", "--graph", "q.svg"]);
    assert_eq!(a.device, PathBuf::from("/dev/sr9"));
    assert!(a.json);
    assert_eq!(
        (a.zones, a.method, a.retries),
        (10, Method::C2, DEFAULT_RETRIES)
    );
    assert_eq!(a.graph, Some(PathBuf::from("q.svg")));
    assert_eq!(parse(&s(&["--help"])), Ok(None));
    for bad in [
        &[][..],
        &["/dev/sr0", "/dev/sr1"],
        &["/dev/sr0", "--zones", "0"],
        &["/dev/sr0", "--method", "pi"],
        &["/dev/sr0", "--frobnicate"],
    ] {
        assert!(parse(&s(bad)).is_err(), "{bad:?}");
    }
}

fn audio_drive() -> AudioDrive {
    let spec = AudioCdSpec::simple(2, 120, 5);
    let fault = |lba, kind| Fault {
        lba,
        bytes: 0..40,
        kind,
    };
    AudioDrive::with_medium(spec.medium().unwrap())
        // Always C2-flagged.
        .with_fault(fault(30, FaultKind::Transient { reads: 1000 }))
        // Fails twice: once in its chunk, once alone; the retry reads it.
        .with_fault(fault(100, FaultKind::Unreadable { reads: 2 }))
        // Never reads.
        .with_fault(fault(200, FaultKind::Unreadable { reads: 1000 }))
}

#[test]
fn c2_scan_of_a_damaged_audio_cd() {
    let mut t = MockTransport::new().with_mmc(audio_drive());
    let a = args(&["--zones", "13"]);
    let q = scan(&mut t, &a, None, &never, &mut Tick(Duration::ZERO)).unwrap();
    allow_listed(&t);
    assert_eq!(q.method, Method::C2);
    assert_eq!(q.read_command, "READ CD (raw, C2 error pointers)");
    assert_eq!(q.ranges, vec![[0, 390]]);
    assert_eq!(q.zones.len(), 13);
    let t = &q.total;
    assert_eq!(t.sectors, 390);
    assert_eq!(t.c2_sectors, 1);
    assert_eq!(t.c2_bytes, 40);
    assert_eq!(t.max_c2_bytes_per_sector, 40);
    assert_eq!(t.retried_sectors, 1);
    assert_eq!(t.unreadable_sectors, 1);
    // Chunks of 100 and 200, the single read of 100, three of 200.
    assert_eq!(t.failed_reads, 2 + 1 + 3);
    // Each zone holds 30 sectors: 30 is in zone 1, 100 in zone 3, 200 in 6.
    assert_eq!(q.zones[1].c2_sectors, 1);
    assert_eq!(q.zones[3].retried_sectors, 1);
    assert_eq!(q.zones[6].unreadable_sectors, 1);
    assert_eq!(
        q.zones.iter().map(|z| z.sectors).sum::<u64>(),
        390,
        "{:?}",
        q.zones
    );
    assert_eq!((q.zones[0].first_lba, q.zones[12].end_lba), (0, 390));
    assert_eq!(q.verdict.level, Level::Damaged);
    assert!(q.notes[0].contains("C1 counts need vendor commands"));
    assert!(q.zones.iter().all(|z| z.speed_x.is_some()));

    // Without the unreadable sector: poor (a retry was needed).
    let q = scan(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &args(&["--range", "0..150"]),
        None,
        &never,
        &mut Tick(Duration::ZERO),
    )
    .unwrap();
    assert_eq!(q.verdict.level, Level::Poor, "{}", q.verdict.text);
    // Only the C2-flagged sector, but 1 of 60 sectors is over 1%.
    let q = scan(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &args(&["--range", "0..60"]),
        None,
        &never,
        &mut Tick(Duration::ZERO),
    )
    .unwrap();
    assert_eq!(q.total.sectors, 60);
    assert_eq!(q.verdict.level, Level::Poor, "1 of 60 is over 1%");
    let q = scan(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &args(&["--range", "200..201", "--method", "speed"]),
        None,
        &never,
        &mut Tick(Duration::ZERO),
    )
    .unwrap();
    assert_eq!(q.method, Method::Speed);
    assert_eq!(q.read_command, "READ CD (raw)");
    assert_eq!(q.total.unreadable_sectors, 1);
}

#[test]
fn the_graph_and_the_reports() {
    let dir = TempDir::new("quality");
    let g = dir.join("q.svg");
    let mut t = MockTransport::new().with_mmc(audio_drive());
    let a = args(&["--json", "--graph", g.to_str().unwrap()]);
    let d = quality_with(&mut t, &a, None, &never, &mut Tick(Duration::ZERO));
    assert_eq!(d.code, 1, "{}", d.err);
    let v: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(v["command"], "quality");
    assert_eq!(v["result"]["verdict"]["level"], "damaged");
    assert_eq!(v["result"]["zones"].as_array().unwrap().len(), 50);
    let svg = fs::read_to_string(&g).unwrap();
    assert!(svg.starts_with("<svg") && svg.trim_end().ends_with("</svg>"));
    for want in [
        "Read speed (x)",
        "Sectors with C2 errors",
        "Unreadable sectors",
    ] {
        assert!(svg.contains(want), "{want}");
    }
    // The graph is never overwritten, and that is checked before the scan.
    let again = quality_with(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &a,
        None,
        &never,
        &mut Tick(Duration::ZERO),
    );
    assert_ne!(again.code, 0);
    assert!(again.err.contains("already exists"), "{}", again.err);
    // Text.
    let d = quality_with(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &args(&["--zones", "4"]),
        None,
        &never,
        &mut Tick(Duration::ZERO),
    );
    for want in ["C2 errors:", "1 sector, 40 bytes", "Verdict:", "damaged:"] {
        assert!(d.out.contains(want), "missing {want:?} in\n{}", d.out);
    }
    // A stop before the first chunk.
    let d = quality_with(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &args(&[]),
        None,
        &|| true,
        &mut Tick(Duration::ZERO),
    );
    assert_eq!(d.code, 130);
}

/// A drive that takes 1 ms per 2048-byte sector, 10 ms in `slow`.
struct Timed {
    drive: SharedDrive,
    now: Rc<Cell<Duration>>,
    slow: std::ops::Range<i64>,
}

impl MmcDevice for Timed {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        if cdb[0] == 0x28 {
            let lba = i64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
            let n = i64::from(u16::from_be_bytes([cdb[7], cdb[8]]));
            let ms: u64 = (lba..lba + n)
                .map(|l| if self.slow.contains(&l) { 10 } else { 1 })
                .sum();
            self.now.set(self.now.get() + Duration::from_millis(ms));
        }
        self.drive.execute(cdb, buf)
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.drive.execute_out(cdb, data)
    }
}

fn dvd(dir: &TempDir) -> (MockTransport, Rc<Cell<Duration>>) {
    let iso = dir.join("d.iso");
    fs::write(&iso, vec![0u8; 2000 * 2048]).unwrap();
    let cfg = DriveConfig {
        serial: "QDVD".into(),
        drive_state: DriveStateModel {
            conditional: vec![ConditionalSector {
                lbas: 500..503,
                max_speed_kbps: Some(1),
                min_retry_count: None,
            }],
            ..DriveStateModel::default()
        },
        ..DriveConfig::default()
    };
    let drive = SharedDrive::new(VirtualDrive::with_medium(
        cfg,
        Medium::open(&iso, Some(MediaKind::DvdRom)).unwrap(),
    ));
    let now = Rc::new(Cell::new(Duration::ZERO));
    let t = MockTransport::new().with_mmc(Timed {
        drive,
        now: now.clone(),
        slow: 1200..1400,
    });
    (t, now)
}

#[test]
fn speed_scan_of_a_dvd() {
    let dir = TempDir::new("quality-dvd");
    let (mut t, now) = dvd(&dir);
    let a = args(&["--zones", "20", "--retries", "1"]);
    let q = scan(&mut t, &a, Some(65_536), &never, &mut Shared(now)).unwrap();
    allow_listed(&t);
    assert_eq!(q.media, MediaFamily::Dvd);
    assert_eq!(q.method, Method::Speed);
    assert_eq!(q.read_command, "READ (10)");
    assert_eq!(q.ranges, vec![[0, 2000]]);
    let tot = &q.total;
    assert_eq!(tot.sectors, 2000);
    assert_eq!(tot.unreadable_sectors, 3);
    assert_eq!(tot.retried_sectors, 0);
    // The chunk, then two attempts at each of the three sectors.
    assert_eq!(tot.failed_reads, 1 + 3 * 2);
    assert_eq!(q.zones[5].unreadable_sectors, 3);
    assert_eq!(q.slow_zones, vec![12, 13]);
    assert_eq!(q.verdict.level, Level::Damaged);
    assert!(q.notes[0].contains("PI/PO"), "{:?}", q.notes);
    // 1 ms per sector: 2048 bytes per ms is about 1.5x.
    let s = q.zones[2].speed_x.unwrap();
    assert!((s - 1000.0 / (1_385_000.0 / 2048.0)).abs() < 0.01, "{s}");

    // Only the slow area: every sector reads, but it slows down.
    let (mut t, now) = dvd(&dir);
    let q = scan(
        &mut t,
        &args(&["--zones", "10", "--range", "1000..2000"]),
        Some(65_536),
        &never,
        &mut Shared(now),
    )
    .unwrap();
    assert_eq!(q.total.unreadable_sectors, 0);
    assert_eq!(q.slow_zones, vec![2, 3]);
    assert_eq!(q.verdict.level, Level::Fair, "{}", q.verdict.text);
    // C2 is for CDs only.
    let (mut t, now) = dvd(&dir);
    let e = scan(
        &mut t,
        &args(&["--method", "c2"]),
        None,
        &never,
        &mut Shared(now),
    )
    .unwrap_err();
    assert!(e.contains("CDs only"), "{e}");
}

#[test]
fn verdicts_and_slow_zones() {
    let t = |c2_sectors, retried, failed, unreadable| Total {
        sectors: 1000,
        c2_sectors,
        c2_bytes: c2_sectors * 3,
        retried_sectors: retried,
        failed_reads: failed,
        unreadable_sectors: unreadable,
        ..Total::default()
    };
    let lv = |m, t: Total, slow| verdict(m, &t, slow).level;
    assert_eq!(lv(Method::C2, t(0, 0, 0, 0), 0), Level::Good);
    assert_eq!(lv(Method::C2, t(5, 0, 0, 0), 0), Level::Fair);
    assert_eq!(lv(Method::C2, t(10, 0, 0, 0), 0), Level::Poor);
    assert_eq!(lv(Method::C2, t(0, 1, 2, 0), 0), Level::Poor);
    assert_eq!(lv(Method::C2, t(0, 0, 0, 1), 0), Level::Damaged);
    assert_eq!(lv(Method::Speed, t(0, 0, 0, 0), 0), Level::Good);
    assert_eq!(lv(Method::Speed, t(0, 0, 0, 0), 2), Level::Fair);
    assert_eq!(lv(Method::Speed, t(0, 0, 1, 0), 0), Level::Fair);
    assert_eq!(lv(Method::Speed, t(0, 1, 1, 0), 0), Level::Poor);

    let z = |s: Option<f64>| Zone {
        speed_x: s,
        ..Zone::default()
    };
    // A CAV-like rise is not slow; a dip is; the first zone (spin-up) is not
    // judged.
    let zones: Vec<Zone> = [1.0, 6.0, 7.0, 8.0, 3.5, 10.0, 11.0, 12.0, 13.0, 14.0]
        .into_iter()
        .map(|v| z(Some(v)))
        .collect();
    assert_eq!(slow_zones(&zones), vec![4]);
    assert!(slow_zones(&[z(None), z(Some(1.0))]).is_empty());
}

/// An audio CD with a solid bad block (100..300) and, after it, a stretch
/// where every other sector fails (320..360).
fn bad_block_drive() -> AudioDrive {
    let spec = AudioCdSpec::simple(2, 120, 5);
    let mut d = AudioDrive::with_medium(spec.medium().unwrap());
    let never = |lba| Fault {
        lba,
        bytes: 0..40,
        kind: FaultKind::Unreadable { reads: 1000 },
    };
    for lba in (100..300).chain((320..360).step_by(2)) {
        d = d.with_fault(never(lba));
    }
    d
}

/// One second per call.
struct Seconds(Duration);
impl Clock for Seconds {
    fn now(&mut self) -> Duration {
        self.0 += Duration::from_secs(1);
        self.0
    }
}

#[test]
fn bad_areas_are_skipped_after_a_few_unreadable_sectors() {
    let reads = |t: &MockTransport| t.sent().iter().filter(|n| n.contains("READ CD")).count();
    // Without skipping: every sector of the block, three attempts each.
    let mut t = MockTransport::new().with_mmc(bad_block_drive());
    let a = args(&["--range", "0..310", "--no-skip", "--area-time", "0"]);
    let q = scan(&mut t, &a, None, &never, &mut Tick(Duration::ZERO)).unwrap();
    assert_eq!(q.total.unreadable_sectors, 200);
    assert_eq!(q.total.unscanned_sectors, 0);
    let slow = reads(&t);
    assert!(slow > 600, "{slow}");

    // By default: four unreadable sectors, then the rest of the block is
    // jumped over and reported as not scanned.
    let mut t = MockTransport::new().with_mmc(bad_block_drive());
    let a = args(&["--range", "0..310", "--area-time", "0"]);
    let q = scan(&mut t, &a, None, &never, &mut Tick(Duration::ZERO)).unwrap();
    allow_listed(&t);
    let tot = &q.total;
    assert!(
        (SKIP_AFTER as u64..30).contains(&tot.unreadable_sectors),
        "{tot:?}"
    );
    assert!(tot.unscanned_sectors > 150, "{tot:?}");
    // Every sector is either scanned or not, and the good ones after the
    // block are read.
    assert_eq!(tot.sectors + tot.unscanned_sectors, 310, "{tot:?}");
    assert!(tot.sectors >= 100 + 4, "{tot:?}");
    let fast = reads(&t);
    assert!(fast < 60, "{fast} reads");
    assert_eq!(q.verdict.level, Level::Damaged);
    assert!(
        q.verdict.text.contains("skipped without reading"),
        "{}",
        q.verdict.text
    );
    assert!(
        q.notes.iter().any(|n| n.contains("--no-skip")),
        "{:?}",
        q.notes
    );
    let text = render(std::path::Path::new("/dev/sr9"), &q);
    assert!(text.contains("Not scanned (bad areas)"), "{text}");

    // Spread damage never makes four in a row; the time limit ends it.
    let a = args(&["--range", "310..390", "--area-time", "5"]);
    let q = scan(
        &mut MockTransport::new().with_mmc(bad_block_drive()),
        &a,
        None,
        &never,
        &mut Seconds(Duration::ZERO),
    )
    .unwrap();
    assert!(q.total.unscanned_sectors > 0, "{:?}", q.total);
    let a = args(&["--range", "310..390", "--area-time", "0"]);
    let q = scan(
        &mut MockTransport::new().with_mmc(bad_block_drive()),
        &a,
        None,
        &never,
        &mut Seconds(Duration::ZERO),
    )
    .unwrap();
    assert_eq!(q.total.unscanned_sectors, 0, "{:?}", q.total);
    assert_eq!(q.total.unreadable_sectors, 20);

    let a = args(&["--area-time", "0", "--no-skip"]);
    assert_eq!((a.area_time_s, a.skip), (0, false));
    assert!(parse(&s(&["/dev/sr0", "--area-time", "x"])).is_err());
}

/// The hatched bands of an SVG: (x, width) of each `class="unscanned"` rect.
fn unscanned_bands(svg: &str) -> Vec<(f64, f64)> {
    let attr = |s: &str, name: &str| -> f64 {
        let k = format!(" {name}=\"");
        let i = s.find(&k).unwrap() + k.len();
        s[i..i + s[i..].find('"').unwrap()].parse().unwrap()
    };
    svg.split("<rect class=\"unscanned\"")
        .skip(1)
        .map(|r| (attr(r, "x"), attr(r, "width")))
        .collect()
}

#[test]
fn zone_counts_match_zone_edges_when_zones_do_not_divide_the_disc() {
    // 2000 sectors in 7 zones (285.7 each). Seen on a real DVD: 790864
    // sectors in 50 zones put one sector of zone 1 into zone 0, and the last
    // zone then showed one sector as not scanned on a clean scan.
    let dir = TempDir::new("quality-zones");
    let (mut t, now) = dvd(&dir);
    let a = args(&["--zones", "7", "--range", "1000..2000"]);
    let q = scan(&mut t, &a, Some(65_536), &never, &mut Shared(now)).unwrap();
    let (mut t, now) = dvd(&dir);
    let b = args(&["--zones", "7", "--range", "0..999"]);
    let r = scan(&mut t, &b, Some(65_536), &never, &mut Shared(now)).unwrap();
    for q in [&q, &r] {
        assert_eq!(q.zones.len(), 7);
        for (i, z) in q.zones.iter().enumerate() {
            assert_eq!(z.sectors, z.planned_sectors, "zone {i}: {z:?}");
            assert_eq!(
                z.sectors,
                (z.end_lba - z.first_lba) as u64,
                "zone {i}: {z:?}"
            );
            assert_eq!(z.not_scanned(), 0, "zone {i}");
        }
        assert!(!svg::render(q, "clean").contains("Not scanned"));
    }
}

#[test]
fn the_graph_shows_unscanned_ranges() {
    // A clean scan: every planned sector read, no hatch and no legend entry.
    let a = args(&["--range", "0..100", "--zones", "10"]);
    let q = scan(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &a,
        None,
        &never,
        &mut Tick(Duration::ZERO),
    )
    .unwrap();
    assert_eq!(q.zones.iter().map(|z| z.planned_sectors).sum::<u64>(), 100);
    assert!(q.zones.iter().all(|z| z.not_scanned() == 0));
    let svg = svg::render(&q, "clean");
    assert!(
        !svg.contains("unscanned") && !svg.contains("Not scanned"),
        "{svg}"
    );

    // Skipped bad areas: hatched in both panels, with a legend entry, and
    // the zones' unscanned sectors add up to the total.
    let a = args(&["--range", "0..310", "--area-time", "0", "--zones", "31"]);
    let q = scan(
        &mut MockTransport::new().with_mmc(bad_block_drive()),
        &a,
        None,
        &never,
        &mut Tick(Duration::ZERO),
    )
    .unwrap();
    let miss: u64 = q.zones.iter().map(Zone::not_scanned).sum();
    assert_eq!(miss, q.total.unscanned_sectors);
    assert!(miss > 150);
    let svg = svg::render(&q, "bad block");
    let zones_missing = q.zones.iter().filter(|z| z.not_scanned() > 0).count();
    let bands = unscanned_bands(&svg);
    assert_eq!(
        bands.len(),
        2 * zones_missing,
        "one band per panel per zone"
    );
    assert!(svg.contains("<pattern id=\"ds-unscanned\""));
    assert!(svg.contains(">Not scanned</text>"));
    assert!(svg.contains("sectors not scanned</title>"));
    // The band of a wholly skipped zone covers the zone's full width.
    let zw = (900.0 - 64.0 - 24.0) / 31.0;
    let full = q
        .zones
        .iter()
        .position(|z| z.sectors == 0 && z.planned_sectors > 0)
        .expect("a zone inside the bad block was not read at all");
    let x0 = 64.0 + zw * full as f64;
    assert!(
        bands
            .iter()
            .any(|&(x, w)| (x - x0).abs() < 0.2 && (w - zw).abs() < 0.2),
        "{bands:?} {x0} {zw}"
    );

    // A stopped scan: the zones it did not reach are hatched, not blank.
    let calls = Cell::new(0u32);
    let stop = || {
        calls.set(calls.get() + 1);
        calls.get() > 2
    };
    let a = args(&["--range", "0..200", "--zones", "10"]);
    let q = scan(
        &mut MockTransport::new().with_mmc(audio_drive()),
        &a,
        None,
        &stop,
        &mut Tick(Duration::ZERO),
    )
    .unwrap();
    assert!(q.stopped);
    let unread = q.zones.iter().filter(|z| z.sectors == 0).count();
    assert!(unread >= 5, "{:?}", q.zones);
    assert!(q.zones.last().unwrap().not_scanned() == q.zones.last().unwrap().planned_sectors);
    let svg = svg::render(&q, "stopped");
    let bands = unscanned_bands(&svg);
    assert!(bands.len() >= 2 * unread, "{bands:?}");
    // The last zone's band ends at the plot's right edge.
    let (x, w) = *bands.last().unwrap();
    assert!((x + w - (900.0 - 24.0)).abs() < 0.2, "{x} {w}");
    assert!(svg.contains(">Not scanned</text>"));
}
