// SPDX-License-Identifier: GPL-3.0-or-later
//! Reconnect and read-timeout tests: a fault-injected source that goes away and
//! comes back (same drive, another drive, another size), a flapping source,
//! Ctrl-C while waiting, a refused safety re-check, and reads that hang until a
//! timeout. Everything runs on a virtual clock with fake devices; nothing sleeps
//! and no device is touched.
//!
//! Provenance: our own tests; fake devices only.

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use drivesalvage_image::engine::{MemMapStore, MemSink, VirtualClock};
use drivesalvage_image::fault::{pattern, FakeDisk, FakeFinder, Fault, FaultSource};
use drivesalvage_image::{
    rescue, rescue_with, BlockSource, BlockStatus, DriveIdentity, EngineEvent, EventKind,
    IdentityMethod, Mapfile, Observer, Progress, ReconnectOptions, Reconnector, Rescue,
    RescueError, RescueOptions, RunEnd,
};

const SS: u64 = 512;
const SIZE: usize = 1 << 20;
const MODEL: &str = "LS 240G S300";
const SERIAL: &str = "AA000000000000008078";

fn opts() -> RescueOptions {
    RescueOptions {
        cluster_sectors: 16,
        slow_delay: Duration::ZERO,
        command_line: "test".into(),
        ..RescueOptions::default()
    }
}

fn me() -> DriveIdentity {
    FakeFinder::ata(MODEL, SERIAL, SIZE as u64)
}

fn disk(path: &str, size: u64, id: DriveIdentity, from_poll: u32) -> FakeDisk {
    FakeDisk {
        path: path.into(),
        dev: 0,
        size,
        identity: Ok(id),
        from_poll,
        until_poll: None,
    }
}

/// While a USB SSD was away, a system NVMe disk of exactly the same size
/// (the standard 256 GB capacity) was sent the ATA identify ioctl (seen on
/// real hardware, docs/HWTEST.md). A disk on the other transport is now
/// ignored by its name, without any command.
#[test]
fn a_same_size_disk_on_the_other_transport_is_not_asked() {
    let mut src = faulty().vanish_at(300 * 1024);
    let mut finder = FakeFinder {
        disks: vec![
            disk("/dev/nvme0n1", SIZE as u64, me(), 1),
            disk("/dev/sdc", SIZE as u64, me(), 3),
        ],
        ..FakeFinder::default()
    };
    let stop = AtomicBool::new(false);
    let r = run_rc(&mut src, &mut finder, &opts(), ropts(), &stop);
    assert_eq!(r.result.expect("run").end, RunEnd::Finished);
    assert!(
        finder.identified.iter().all(|p| !p.ends_with("nvme0n1")),
        "{:?}",
        finder.identified
    );
    assert_eq!(src.reopened(), [PathBuf::from("/dev/sdc")]);
    let ignored = r.rec.text(EventKind::SourceIgnored);
    assert!(
        ignored
            .iter()
            .any(|m| m.contains("/dev/nvme0n1") && m.contains("NVMe namespace")),
        "{ignored:?}"
    );
}

fn ropts() -> ReconnectOptions {
    ReconnectOptions {
        max_wait: Duration::from_secs(60),
        max_reconnects: 20,
        poll_interval: Duration::from_secs(1),
    }
}

#[derive(Default)]
struct Rec {
    events: Vec<EngineEvent>,
}

impl Observer for Rec {
    fn progress(&mut self, _p: &Progress) {}
    fn event(&mut self, e: &EngineEvent) {
        self.events.push(e.clone());
    }
}

impl Rec {
    fn kinds(&self) -> Vec<EventKind> {
        self.events.iter().map(|e| e.kind).collect()
    }
    fn count(&self, k: EventKind) -> usize {
        self.events.iter().filter(|e| e.kind == k).count()
    }
    fn text(&self, k: EventKind) -> Vec<&str> {
        self.events
            .iter()
            .filter(|e| e.kind == k)
            .map(|e| e.message.as_str())
            .collect()
    }
}

struct Run {
    result: Result<drivesalvage_image::RescueReport, RescueError>,
    sink: MemSink,
    store: MemMapStore,
    rec: Rec,
}

/// Run `src` with a [`Reconnector`] over `finder` (whose clock is the engine's).
fn run_rc(
    src: &mut FaultSource,
    finder: &mut FakeFinder,
    o: &RescueOptions,
    ro: ReconnectOptions,
    stop: &AtomicBool,
) -> Run {
    run_rc_as(src, finder, o, ro, stop, me())
}

fn run_rc_as(
    src: &mut FaultSource,
    finder: &mut FakeFinder,
    o: &RescueOptions,
    ro: ReconnectOptions,
    stop: &AtomicBool,
    want: DriveIdentity,
) -> Run {
    let clock = finder.clock.clone();
    let mut sink = MemSink::default();
    let mut store = MemMapStore::default();
    let mut rec = Rec::default();
    let mut rc = Reconnector::new(finder, want, SIZE as u64, "/dev/sdb".into(), ro).unwrap();
    let result = rescue_with(
        Rescue {
            source: src,
            sink: &mut sink,
            store: &mut store,
            observer: &mut rec,
            clock: &clock,
            stop,
        },
        Some(&mut rc),
        None,
        o,
    );
    Run {
        result,
        sink,
        store,
        rec,
    }
}

fn plain(src: &mut FaultSource, o: &RescueOptions) -> (Mapfile, MemSink, Progress, Rec) {
    let clock = VirtualClock::default();
    let mut sink = MemSink::default();
    let mut store = MemMapStore::default();
    let mut rec = Rec::default();
    let r = rescue(
        Rescue {
            source: src,
            sink: &mut sink,
            store: &mut store,
            observer: &mut rec,
            clock: &clock,
            stop: &AtomicBool::new(false),
        },
        None,
        o,
    )
    .unwrap();
    assert_eq!(r.end, RunEnd::Finished);
    (r.map, sink, r.progress, rec)
}

fn blocks(m: &Mapfile) -> Vec<(u64, u64, char)> {
    m.blocks
        .iter()
        .map(|b| (b.pos, b.size, b.status.as_char()))
        .collect()
}

fn faulty() -> FaultSource {
    FaultSource::new(SIZE, SS as u32)
        .bad(100 * SS, 3 * SS)
        .bad(700 * SS, SS)
        .fault(1500 * SS, SS, Fault::Intermittent(2))
}

/// The index of the read during which the source went away.
fn gone_read(src: &FaultSource, at: u64) -> usize {
    src.reads()
        .iter()
        .position(|r| r.pos <= at && at < r.pos + r.len as u64 && r.good == 0)
        .expect("the read that lost the source")
}

#[test]
fn resume_after_reconnect_gives_the_same_image_as_an_uninterrupted_run() {
    let (want_map, want_sink, _, _) = plain(&mut faulty(), &opts());

    let lost_at = 300 * 1024; // inside the cluster at 294912..303104
    let mut src = faulty().vanish_at(lost_at);
    let mut finder = FakeFinder {
        disks: vec![disk("/dev/sdc", SIZE as u64, me(), 4)],
        ..FakeFinder::default()
    };
    let stop = AtomicBool::new(false);
    let r = run_rc(&mut src, &mut finder, &opts(), ropts(), &stop);
    let rep = r.result.expect("run");
    assert_eq!(rep.end, RunEnd::Finished);
    assert_eq!(blocks(&rep.map), blocks(&want_map));
    assert_eq!(r.sink.data, want_sink.data, "same image");
    assert_eq!(rep.progress.reconnects, 1);
    assert_eq!(src.reopened(), [PathBuf::from("/dev/sdc")]);
    assert_eq!(finder.rechecked, [PathBuf::from("/dev/sdc")]);
    assert_eq!(finder.adopted, [PathBuf::from("/dev/sdc")]);
    // Three empty polls, one sleep between each: 3 s of (virtual) waiting.
    assert_eq!(finder.polls, 4);
    assert_eq!(finder.slept, Duration::from_secs(3));

    // The story, in order.
    let k = r.rec.kinds();
    let lost = k.iter().position(|&x| x == EventKind::SourceLost).unwrap();
    assert_eq!(k[lost + 1], EventKind::SourceWaiting);
    let back = k.iter().position(|&x| x == EventKind::SourceBack).unwrap();
    let resumed = k
        .iter()
        .position(|&x| x == EventKind::SourceResumed)
        .unwrap();
    assert!(lost < back && back < resumed);
    assert!(r.rec.text(EventKind::SourceLost)[0].contains("mapfile was saved"));
    let backs = r.rec.text(EventKind::SourceBack);
    assert!(backs[0].contains("reappeared as /dev/sdc (identity matched"));
    assert!(backs[0].contains(SERIAL), "{}", backs[0]);
    assert!(backs[1].contains("pre-flight checks passed on /dev/sdc"));
    assert!(r.rec.text(EventKind::SourceResumed)[0].contains("/dev/sdc"));

    // The mapfile saved while waiting marks the lost read non-trimmed and is
    // GNU format (it parses back).
    let suspect = |m: &&Mapfile| {
        m.blocks
            .iter()
            .any(|b| b.status == BlockStatus::NonTrimmed && b.pos <= lost_at && lost_at < b.end())
    };
    let lost_save = r
        .store
        .saves
        .iter()
        .find(suspect)
        .expect("a save with the suspect area");
    // It is the first save after the loss: the one the engine made before
    // waiting (the next save comes only after the reconnect).
    let first_after = r.store.saves.iter().position(|m| suspect(&m)).unwrap();
    assert!(first_after > 0);
    assert_eq!(
        Mapfile::parse(&lost_save.to_canonical_string()).unwrap(),
        *lost_save
    );

    // Wear: after the reconnect the engine did not go straight back to the read
    // that hung; it skipped ahead by the skip size (64 KiB).
    let g = gone_read(&src, lost_at);
    let lost_read = src.reads()[g];
    let next = src.reads()[g + 1];
    assert!(
        next.pos >= lost_read.pos + lost_read.len as u64 + 65536,
        "{lost_read:?} then {next:?}"
    );
}

#[test]
fn another_drive_is_never_adopted() {
    let other = FakeFinder::ata(MODEL, "AA000000000000009999", SIZE as u64);
    let mut src = FaultSource::new(SIZE, 512).vanish_at(4096);
    let mut finder = FakeFinder {
        disks: vec![
            disk("/dev/sdd", SIZE as u64, other.clone(), 1),
            disk("/dev/sdc", SIZE as u64, me(), 6),
        ],
        ..FakeFinder::default()
    };
    let r = run_rc(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
    );
    assert_eq!(r.result.unwrap().end, RunEnd::Finished);
    assert_eq!(src.reopened(), [PathBuf::from("/dev/sdc")]);
    // sdd was asked once, then cached (sdc, listed first, matched before sdd
    // was asked again); it was logged once.
    let asked_sdd = finder
        .identified
        .iter()
        .filter(|p| p.ends_with("sdd"))
        .count();
    assert_eq!(asked_sdd, 1);
    let ignored = r.rec.text(EventKind::SourceIgnored);
    assert_eq!(ignored.len(), 1, "{ignored:?}");
    assert!(ignored[0].contains("/dev/sdd") && ignored[0].contains("9999"));

    // Only the other drive comes back: the run stops after the wait, unchanged.
    let mut src = FaultSource::new(SIZE, 512).vanish_at(4096);
    let mut finder = FakeFinder {
        disks: vec![disk("/dev/sdd", SIZE as u64, other, 1)],
        ..FakeFinder::default()
    };
    let r = run_rc(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
    );
    let e = r.result.unwrap_err().to_string();
    assert!(e.contains("did not come back within 60 s"), "{e}");
    assert!(e.contains("fatal read error at byte 0"), "{e}");
    assert!(src.reopened().is_empty());
    assert_eq!(finder.slept, Duration::from_secs(60));
    assert_eq!(finder.identified.len(), 1, "cached while nothing changed");
    // The failure was saved, with the lost read marked.
    let last = r.store.last().unwrap();
    assert_eq!(last.blocks[0].status, BlockStatus::NonTrimmed);
    assert_eq!(r.rec.count(EventKind::Failed), 1);
}

#[test]
fn another_size_is_refused_without_asking_the_disk() {
    let mut src = FaultSource::new(SIZE, 512).vanish_at(4096);
    let mut finder = FakeFinder {
        disks: vec![
            // The same identity, but the size changed (e.g. a drive in a
            // degraded mode); and a 0-byte node.
            disk("/dev/sdc", SIZE as u64 - 512, me(), 1),
            disk("/dev/sde", 0, me(), 1),
        ],
        ..FakeFinder::default()
    };
    let r = run_rc(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
    );
    assert!(r.result.is_err());
    assert!(
        finder.identified.is_empty(),
        "no command to a disk of another size"
    );
    assert!(src.reopened().is_empty());
    let ignored = r.rec.text(EventKind::SourceIgnored);
    assert_eq!(ignored.len(), 2, "each logged once: {ignored:?}");
    assert!(ignored
        .iter()
        .any(|m| m.contains("/dev/sdc: 1048064 bytes")));
}

#[test]
fn max_reconnects_is_respected() {
    let mut src = FaultSource::new(SIZE, 512)
        .vanish_at(10_000)
        .vanish_at(200_000)
        .vanish_at(400_000);
    let mut finder = FakeFinder {
        disks: vec![disk("/dev/sdc", SIZE as u64, me(), 1)],
        ..FakeFinder::default()
    };
    let ro = ReconnectOptions {
        max_reconnects: 2,
        ..ropts()
    };
    let r = run_rc(&mut src, &mut finder, &opts(), ro, &AtomicBool::new(false));
    let e = r.result.unwrap_err().to_string();
    assert!(e.contains("after 2 reconnect(s)"), "{e}");
    assert!(e.contains("--max-reconnects"), "{e}");
    assert_eq!(src.reopened().len(), 2);
    assert_eq!(r.rec.count(EventKind::SourceResumed), 2);
    assert_eq!(r.rec.count(EventKind::SourceLost), 3);
    // No waiting at all for the third.
    assert_eq!(r.rec.count(EventKind::SourceWaiting), 2);
}

#[test]
fn ctrl_c_while_waiting_stops_cleanly() {
    let flag = Arc::new(AtomicBool::new(false));
    let mut src = FaultSource::new(SIZE, 512).vanish_at(50_000);
    let mut finder = FakeFinder {
        stop_at_poll: Some((3, flag.clone())),
        ..FakeFinder::default()
    };
    let r = run_rc(&mut src, &mut finder, &opts(), ropts(), &flag);
    let rep = r.result.unwrap();
    assert_eq!(rep.end, RunEnd::Interrupted);
    assert_eq!(finder.polls, 3);
    assert!(src.reopened().is_empty());
    let m = r.store.last().unwrap();
    assert_eq!(m, &rep.map);
    assert!(m.blocks.iter().any(|b| b.status == BlockStatus::NonTrimmed));
    assert!(m.has_progress());
    assert_eq!(r.rec.count(EventKind::Interrupted), 1);
}

#[test]
fn refused_safety_recheck_stops_the_run() {
    let mut src = FaultSource::new(SIZE, 512).vanish_at(50_000);
    let mut finder = FakeFinder {
        disks: vec![disk("/dev/sdc", SIZE as u64, me(), 2)],
        refuse: Some("source-mounts: /media/x is mounted read-write".into()),
        ..FakeFinder::default()
    };
    let r = run_rc(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
    );
    let e = r.result.unwrap_err().to_string();
    assert!(e.contains("pre-flight checks refused it"), "{e}");
    assert!(e.contains("mounted read-write"), "{e}");
    assert!(src.reopened().is_empty(), "never reopened");
    assert!(src.is_gone());
    assert!(finder.adopted.is_empty());
}

#[test]
fn a_node_not_ready_yet_is_tried_again() {
    let mut src = FaultSource::new(SIZE, 512)
        .vanish_at(50_000)
        .reopen_failures(2);
    let mut finder = FakeFinder {
        disks: vec![disk("/dev/sdc", SIZE as u64, me(), 1)],
        ..FakeFinder::default()
    };
    let r = run_rc(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
    );
    assert_eq!(r.result.unwrap().end, RunEnd::Finished);
    assert_eq!(finder.polls, 3);
    assert_eq!(r.sink.data, pattern(SIZE));

    // A failure to prepare the new node (e.g. the read timeout) stops the run.
    let mut src = FaultSource::new(SIZE, 512).vanish_at(50_000);
    let mut finder = FakeFinder {
        disks: vec![disk("/dev/sdc", SIZE as u64, me(), 1)],
        adopt_error: Some("cannot write timeout".into()),
        ..FakeFinder::default()
    };
    let r = run_rc(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
    );
    assert!(r
        .result
        .unwrap_err()
        .to_string()
        .contains("could not prepare it: cannot write timeout"));
}

#[test]
fn without_reconnect_a_lost_source_stops_as_before() {
    let mut src = FaultSource::new(SIZE, 512).vanish_at(50_000);
    let clock = VirtualClock::default();
    let mut sink = MemSink::default();
    let mut store = MemMapStore::default();
    let r = rescue(
        Rescue {
            source: &mut src,
            sink: &mut sink,
            store: &mut store,
            observer: &mut (),
            clock: &clock,
            stop: &AtomicBool::new(false),
        },
        None,
        &opts(),
    );
    match r {
        Err(RescueError::Source { pos, error }) => {
            assert_eq!(pos, 49152);
            assert!(error.to_string().contains("went away"));
        }
        other => panic!("{other:?}"),
    }
    // Nothing marked: without reconnect the map is as it was.
    let m = store.last().unwrap();
    assert!(m.blocks.iter().all(|b| b.status != BlockStatus::NonTrimmed));
}

#[test]
fn identities_that_cannot_tell_drives_apart_are_refused() {
    let mut f = FakeFinder::default();
    for serial in ["", "   ", "0000000000"] {
        let id = FakeFinder::ata(MODEL, serial, 1);
        let e = Reconnector::new(&mut f, id, 1, "/dev/sdb".into(), ropts())
            .err()
            .unwrap();
        assert!(e.contains("serial"), "{e}");
    }
    let links = DriveIdentity {
        method: IdentityMethod::ByIdLink,
        model: String::new(),
        serial: String::new(),
        reported_bytes: None,
        namespace: None,
        links: Vec::new(),
    };
    assert!(Reconnector::new(&mut f, links.clone(), 1, "/dev/sdb".into(), ropts()).is_err());
    let links = DriveIdentity {
        links: vec!["usb-JMicron_Generic_0123456789-0:0".into()],
        ..links
    };
    assert!(Reconnector::new(&mut f, links, 1, "/dev/sdb".into(), ropts()).is_ok());
}

fn scsi(serial: &str, naa: &str) -> DriveIdentity {
    DriveIdentity {
        method: IdentityMethod::ScsiVpd,
        model: "SEAGATE ST373455LW".into(),
        serial: serial.into(),
        reported_bytes: Some(SIZE as u128),
        namespace: None,
        links: if naa.is_empty() {
            Vec::new()
        } else {
            vec![format!("naa:{naa}")]
        },
    }
}

#[test]
fn a_scsi_disk_is_found_again_by_its_vpd_identity() {
    let me = scsi("3LQ0ABCD", "5000c50012345678");
    // Same model, size and serial but another logical unit name: not adopted.
    let twin = scsi("3LQ0ABCD", "5000c50087654321");
    let mut src = FaultSource::new(SIZE, 512).vanish_at(4096);
    let mut finder = FakeFinder {
        disks: vec![
            disk("/dev/sdd", SIZE as u64, twin, 1),
            disk("/dev/sdf", SIZE as u64, me.clone(), 3),
        ],
        ..FakeFinder::default()
    };
    let r = run_rc_as(
        &mut src,
        &mut finder,
        &opts(),
        ropts(),
        &AtomicBool::new(false),
        me,
    );
    assert_eq!(r.result.unwrap().end, RunEnd::Finished);
    assert_eq!(src.reopened(), [PathBuf::from("/dev/sdf")]);
    let ignored = r.rec.text(EventKind::SourceIgnored);
    assert!(
        ignored
            .iter()
            .any(|m| m.contains("/dev/sdd") && m.contains("87654321")),
        "{ignored:?}"
    );
    // Neither a serial nor a designator: refused up front.
    let mut f = FakeFinder::default();
    let e = Reconnector::new(&mut f, scsi("  ", ""), 1, "/dev/sdb".into(), ropts())
        .err()
        .unwrap();
    assert!(e.contains("VPD 80h"), "{e}");
    assert!(Reconnector::new(
        &mut f,
        scsi("", "5000c500aa"),
        1,
        "/dev/sdb".into(),
        ropts()
    )
    .is_ok());
}

// ---- read timeouts ----------------------------------------------------------

fn hang_opts() -> RescueOptions {
    RescueOptions {
        read_timeout: Some(Duration::from_secs(5)),
        ..opts()
    }
}

fn reads_of(src: &FaultSource, s: u64) -> usize {
    let p = s * SS;
    src.reads()
        .iter()
        .filter(|r| r.pos <= p && p < r.pos + r.len as u64 && p <= r.pos + r.good as u64)
        .count()
}

#[test]
fn a_timed_out_read_skips_ahead_and_is_read_again_later() {
    let hung = 600u64; // sector index
    let clock = VirtualClock::default();
    let mut src = FaultSource::new(SIZE, 512)
        .fault(hung * SS, SS, Fault::Hang(2))
        .read_timeout(Duration::from_secs(5))
        .with_clock(clock.clone(), 1);
    let mut sink = MemSink::default();
    let mut store = MemMapStore::default();
    let mut rec = Rec::default();
    let r = rescue(
        Rescue {
            source: &mut src,
            sink: &mut sink,
            store: &mut store,
            observer: &mut rec,
            clock: &clock,
            stop: &AtomicBool::new(false),
        },
        None,
        &hang_opts(),
    )
    .unwrap();
    assert_eq!(r.end, RunEnd::Finished);
    assert_eq!(blocks(&r.map), [(0, SIZE as u64, '+')]);
    assert_eq!(sink.data, pattern(SIZE));
    assert_eq!(r.progress.timeouts, 1);
    assert_eq!(r.progress.read_errors, 1);
    let t = rec.text(EventKind::ReadTimedOut);
    assert_eq!(t.len(), 1);
    assert!(t[0].contains("timed out after 5.0 s"), "{}", t[0]);
    // Pass 1 skipped 64 KiB past the cluster that hung.
    let i = src
        .reads()
        .iter()
        .position(|r| r.good < r.len)
        .expect("the hung read");
    let (a, b) = (src.reads()[i], src.reads()[i + 1]);
    assert!(b.pos >= a.pos + a.len as u64 + 65536, "{a:?} then {b:?}");
    // The hung sector was read again later (and then worked).
    assert_eq!(reads_of(&src, hung), 2);
    // The run kept the non-trimmed state in the mapfile in between.
    assert!(store
        .saves
        .iter()
        .any(|m| m.blocks.iter().any(|b| b.status == BlockStatus::NonTrimmed)));
}

#[test]
fn the_engine_counts_a_slow_failure_as_a_timeout() {
    // No source-side timeout: the hang costs the kernel's 30 s and fails as a
    // media error; with read_timeout 5 s the engine still calls it a timeout.
    let clock = VirtualClock::default();
    let mut src = FaultSource::new(SIZE, 512)
        .fault(600 * SS, SS, Fault::Hang(2))
        .with_clock(clock.clone(), 1);
    let mut sink = MemSink::default();
    let mut store = MemMapStore::default();
    let mut rec = Rec::default();
    let r = rescue(
        Rescue {
            source: &mut src,
            sink: &mut sink,
            store: &mut store,
            observer: &mut rec,
            clock: &clock,
            stop: &AtomicBool::new(false),
        },
        None,
        &hang_opts(),
    )
    .unwrap();
    assert_eq!(r.progress.timeouts, 1);
    assert!(rec.text(EventKind::ReadTimedOut)[0].contains("after 30.0 s"));
    // Without the option it is an ordinary media error.
    let (m, _, p, rec) = plain(
        &mut FaultSource::new(SIZE, 512)
            .fault(600 * SS, SS, Fault::Hang(2))
            .with_clock(VirtualClock::default(), 1),
        &opts(),
    );
    assert_eq!(p.timeouts, 0);
    assert_eq!(rec.count(EventKind::ReadTimedOut), 0);
    assert_eq!(blocks(&m), [(0, SIZE as u64, '+')]);
}

#[test]
fn a_sector_that_times_out_while_trimming_is_scraped_not_marked_bad() {
    // Hangs in pass 1 and again while trimming, reads on the third attempt.
    let hung = 600u64;
    let mk = || {
        FaultSource::new(SIZE, 512)
            .fault(hung * SS, SS, Fault::Hang(3))
            .read_timeout(Duration::from_secs(5))
    };
    let mut src = mk();
    let (m, sink, p, _) = plain(&mut src, &hang_opts());
    assert_eq!(p.timeouts, 2);
    assert_eq!(blocks(&m), [(0, SIZE as u64, '+')]);
    assert_eq!(sink.data, pattern(SIZE));
    assert_eq!(reads_of(&src, hung), 3);

    // A plain bad sector is still marked bad while trimming (scraping skips it).
    let mut src = FaultSource::new(SIZE, 512).fault(hung * SS, SS, Fault::Intermittent(3));
    let (m, _, _, _) = plain(&mut src, &opts());
    let bad: BTreeSet<u64> = m
        .blocks
        .iter()
        .filter(|b| b.status == BlockStatus::BadSector)
        .map(|b| b.pos / SS)
        .collect();
    assert_eq!(bad, BTreeSet::from([hung]));
}

#[test]
fn a_file_source_cannot_be_reopened() {
    let tmp = common::TempDir::new("reopen");
    let p = tmp.join("img");
    std::fs::write(&p, [0u8; 4096]).unwrap();
    let mut s = drivesalvage_image::PreadSource::open(&p, 512, false).unwrap();
    let e = s.reopen(&p).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::Unsupported);
}
