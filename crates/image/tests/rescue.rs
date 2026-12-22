// SPDX-License-Identifier: GPL-3.0-or-later
//! Native imaging engine tests: fault-injection scenarios with exact expected
//! mapfiles, resume after an interruption at every read, reverse passes, domain
//! limits, real files (read-only source, atomic GNU-format mapfile), sparse
//! output and fatal errors. No device is touched.
//!
//! Provenance: our own tests; fake devices and temporary files only.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use drivesalvage_image::engine::{MemMapStore, MemSink, VirtualClock};
use drivesalvage_image::fault::{pattern, Fault, FaultSource};
use drivesalvage_image::{
    rescue, AtomicMapfile, Block, BlockSource, BlockStatus, Domain, EngineEvent, EventKind,
    Mapfile, Observer, Phase, PreadSource, Progress, ReadError, Rescue, RescueError, RescueOptions,
    RunEnd,
};

use common::TempDir;

const SS: u64 = 512;
const SIZE: usize = 1 << 20;

fn opts() -> RescueOptions {
    RescueOptions {
        cluster_sectors: 16,
        slow_delay: Duration::ZERO,
        command_line: "test".into(),
        ..RescueOptions::default()
    }
}

struct Outcome {
    end: RunEnd,
    map: Mapfile,
    store: MemMapStore,
    events: Vec<EngineEvent>,
    progress: Progress,
}

#[derive(Default)]
struct Rec {
    events: Vec<EngineEvent>,
    progress: usize,
}

impl Observer for Rec {
    fn progress(&mut self, _p: &Progress) {
        self.progress += 1;
    }
    fn event(&mut self, e: &EngineEvent) {
        self.events.push(e.clone());
    }
}

fn run_with(
    src: &mut dyn BlockSource,
    sink: &mut MemSink,
    initial: Option<&Mapfile>,
    o: &RescueOptions,
    stop: &AtomicBool,
    clock: &VirtualClock,
) -> Result<Outcome, RescueError> {
    let mut store = MemMapStore::default();
    let mut rec = Rec::default();
    let r = rescue(
        Rescue {
            source: src,
            sink,
            store: &mut store,
            observer: &mut rec,
            clock,
            stop,
        },
        initial,
        o,
    )?;
    Ok(Outcome {
        end: r.end,
        map: r.map,
        store,
        events: rec.events,
        progress: r.progress,
    })
}

fn run(src: &mut FaultSource, o: &RescueOptions) -> (Outcome, MemSink) {
    let mut sink = MemSink::default();
    let out = run_with(
        src,
        &mut sink,
        None,
        o,
        &AtomicBool::new(false),
        &VirtualClock::default(),
    )
    .unwrap();
    (out, sink)
}

/// Blocks as `(pos, size, status char)`.
fn blocks(m: &Mapfile) -> Vec<(u64, u64, char)> {
    m.blocks
        .iter()
        .map(|b| (b.pos, b.size, b.status.as_char()))
        .collect()
}

/// The expected final map when every sector outside `bad` (sector indexes) was
/// read and every sector in it failed: `+` everywhere else, merged.
fn expect_bad(size: u64, bad: &BTreeSet<u64>) -> Vec<(u64, u64, char)> {
    let mut out: Vec<(u64, u64, char)> = Vec::new();
    for s in 0..size.div_ceil(SS) {
        let c = if bad.contains(&s) { '-' } else { '+' };
        let (p, n) = (s * SS, SS.min(size - s * SS));
        match out.last_mut() {
            Some(l) if l.2 == c => l.1 += n,
            _ => out.push((p, n, c)),
        }
    }
    out
}

fn sectors(range: std::ops::Range<u64>) -> BTreeSet<u64> {
    range.collect()
}

/// Destination equals the source wherever the map says finished, and is zero
/// (never written) everywhere else.
fn check_dest(map: &Mapfile, src: &[u8], dest: &[u8]) {
    for b in &map.blocks {
        let (s, e) = (b.pos as usize, b.end() as usize);
        let got = &dest.get(s..e.min(dest.len())).unwrap_or(&[]);
        if b.status == BlockStatus::Finished {
            assert_eq!(got.len(), e - s, "dest too short for {b:?}");
            assert!(got == &&src[s..e], "dest differs from source in {b:?}");
        } else {
            assert!(got.iter().all(|&x| x == 0), "unfinished {b:?} was written");
        }
    }
}

/// Reads that touched sector `s` (and reached it: a read stops at its first
/// failing sector).
fn reads_of(src: &FaultSource, s: u64) -> usize {
    let p = s * SS;
    src.reads()
        .iter()
        .filter(|r| r.pos <= p && p < r.pos + r.len as u64 && p <= r.pos + r.good as u64)
        .count()
}

#[test]
fn clean_source_is_copied_in_clusters() {
    let mut src = FaultSource::new(SIZE, 512);
    let (out, sink) = run(&mut src, &opts());
    assert_eq!(out.end, RunEnd::Finished);
    assert_eq!(blocks(&out.map), [(0, SIZE as u64, '+')]);
    assert_eq!(out.map.current.phase, Phase::Finished);
    assert_eq!(sink.data, src.data());
    assert_eq!(src.reads().len(), SIZE / 8192, "one read per 8 KiB cluster");
    assert!(src.reads().iter().all(|r| r.len == 8192));
}

#[test]
fn single_bad_sector() {
    let mut src = FaultSource::new(SIZE, 512).bad(100 * SS, SS);
    let (out, sink) = run(&mut src, &opts());
    assert_eq!(
        blocks(&out.map),
        [
            (0, 100 * SS, '+'),
            (100 * SS, SS, '-'),
            (101 * SS, SIZE as u64 - 101 * SS, '+')
        ]
    );
    check_dest(&out.map, src.data(), &sink.data);
    // Tried twice: in the failed cluster read, then once while trimming.
    assert_eq!(reads_of(&src, 100), 2);
    assert_eq!(out.progress.bad_areas, 1);
    assert_eq!(out.progress.bad_sector, SS);
    assert_eq!(out.progress.read_errors, 2);
}

#[test]
fn single_bad_sector_without_partial_reads() {
    let mut src = FaultSource::new(SIZE, 512)
        .bad(100 * SS, SS)
        .partial_reads(false);
    let (out, sink) = run(&mut src, &opts());
    assert_eq!(
        blocks(&out.map),
        expect_bad(SIZE as u64, &sectors(100..101))
    );
    check_dest(&out.map, src.data(), &sink.data);
}

#[test]
fn bad_cluster_and_large_bad_area() {
    // 40 bad sectors straddling cluster boundaries, and a 300-sector bad area.
    let mut src = FaultSource::new(SIZE, 512)
        .bad(200 * SS, 40 * SS)
        .bad(1200 * SS, 300 * SS);
    let (out, sink) = run(&mut src, &opts());
    let bad: BTreeSet<u64> = (200..240).chain(1200..1500).collect();
    assert_eq!(blocks(&out.map), expect_bad(SIZE as u64, &bad));
    check_dest(&out.map, src.data(), &sink.data);
    // Each bad sector is tried at most twice without retries.
    for s in &bad {
        assert!(
            reads_of(&src, *s) <= 2,
            "sector {s} read {} times",
            reads_of(&src, *s)
        );
    }
}

#[test]
fn many_scattered_errors() {
    let bad: BTreeSet<u64> = (5..2048).step_by(37).collect();
    let mut src = FaultSource::new(SIZE, 512);
    for s in &bad {
        src = src.bad(s * SS, SS);
    }
    let (out, sink) = run(&mut src, &opts());
    assert_eq!(blocks(&out.map), expect_bad(SIZE as u64, &bad));
    check_dest(&out.map, src.data(), &sink.data);
    assert_eq!(out.progress.bad_areas, bad.len() as u64);
}

#[test]
fn errors_at_start_and_end() {
    let last = SIZE as u64 / SS - 1;
    let mut src = FaultSource::new(SIZE, 512).bad(0, SS).bad(last * SS, SS);
    let (out, sink) = run(&mut src, &opts());
    assert_eq!(
        blocks(&out.map),
        [
            (0, SS, '-'),
            (SS, SIZE as u64 - 2 * SS, '+'),
            (last * SS, SS, '-')
        ]
    );
    check_dest(&out.map, src.data(), &sink.data);
}

#[test]
fn odd_size_source() {
    // A size that is not a multiple of the sector size; the last sector is short.
    let size = SIZE - 300;
    let mut src = FaultSource::new(size, 512).bad(size as u64 - 100, 1);
    let (out, sink) = run(&mut src, &opts());
    let last = (size as u64 / SS) * SS;
    assert_eq!(
        blocks(&out.map),
        [(0, last, '+'), (last, size as u64 - last, '-')]
    );
    check_dest(&out.map, src.data(), &sink.data);
}

#[test]
fn intermittent_sector_is_recovered_by_retrying() {
    // Fails on attempts 1-3, reads on the 4th: copying (1), trimming (2),
    // retry pass 1 (3), retry pass 2 (4).
    let make = || FaultSource::new(SIZE, 512).fault(300 * SS, SS, Fault::Intermittent(4));
    let mut src = make();
    let (out, _) = run(
        &mut src,
        &RescueOptions {
            retry_passes: 1,
            ..opts()
        },
    );
    assert_eq!(
        blocks(&out.map),
        expect_bad(SIZE as u64, &sectors(300..301))
    );

    let mut src = make();
    let (out, sink) = run(
        &mut src,
        &RescueOptions {
            retry_passes: 2,
            ..opts()
        },
    );
    assert_eq!(blocks(&out.map), [(0, SIZE as u64, '+')]);
    assert_eq!(sink.data, src.data());
    assert_eq!(reads_of(&src, 300), 4);
    // Retry pass 1 ran backwards, pass 2 forwards.
    let retries: Vec<_> = out
        .events
        .iter()
        .filter(|e| e.kind == EventKind::PassStarted && e.progress.phase == Phase::Retrying)
        .map(|e| (e.progress.pass, e.progress.direction))
        .collect();
    use drivesalvage_image::Direction::*;
    assert_eq!(retries, [(1, Backwards), (2, Forwards)]);
}

#[test]
fn no_scrape_leaves_non_scraped_and_retries_need_a_new_run() {
    // A bad area wide enough to leave an untrimmed middle.
    let mut src = FaultSource::new(SIZE, 512).bad(600 * SS, 40 * SS);
    let o = RescueOptions {
        no_scrape: true,
        ..opts()
    };
    let (out, mut sink) = run(&mut src, &o);
    let m = &out.map;
    assert!(m.blocks.iter().any(|b| b.status == BlockStatus::NonScraped));
    assert_eq!(m.blocks.iter().map(|b| b.size).sum::<u64>(), SIZE as u64);
    // A second run (scraping on) finishes the job from the saved mapfile.
    let saved = Mapfile::parse(&out.store.last().unwrap().to_canonical_string()).unwrap();
    let out2 = run_with(
        &mut src,
        &mut sink,
        Some(&saved),
        &opts(),
        &AtomicBool::new(false),
        &VirtualClock::default(),
    )
    .unwrap();
    assert_eq!(
        blocks(&out2.map),
        expect_bad(SIZE as u64, &sectors(600..640))
    );
    check_dest(&out2.map, src.data(), &sink.data);
}

/// The scenario used for the interruption tests: every phase has work.
fn busy_source(clock: Option<&VirtualClock>) -> FaultSource {
    let mut s = FaultSource::new(SIZE, 512)
        .bad(400 * SS, SS) // pass 1 error, then a skip ...
        .bad(450 * SS, SS) // ... into another error: pass 2 leaves work for sweeping
        .bad(600 * SS, 40 * SS) // an area that needs scraping
        .fault(1000 * SS, SS, Fault::Intermittent(3)) // recovered by retrying
        .fault(1400 * SS, 100 * SS, Fault::Slow(1000)) // skipped as slow, read in pass 3
        .bad(2047 * SS, SS); // last sector
    if let Some(c) = clock {
        s = s.with_clock(c.clone(), 1);
    }
    s
}

fn busy_opts() -> RescueOptions {
    RescueOptions {
        retry_passes: 3,
        min_read_rate: Some(100_000_000),
        mapfile_interval: Duration::from_micros(200),
        ..opts()
    }
}

fn busy_expected() -> Vec<(u64, u64, char)> {
    let bad: BTreeSet<u64> = [400, 450, 2047].into_iter().chain(600..640).collect();
    expect_bad(SIZE as u64, &bad)
}

#[test]
fn busy_scenario_uses_every_phase() {
    let clock = VirtualClock::default();
    let mut src = busy_source(Some(&clock));
    let mut sink = MemSink::default();
    let out = run_with(
        &mut src,
        &mut sink,
        None,
        &busy_opts(),
        &AtomicBool::new(false),
        &clock,
    )
    .unwrap();
    assert_eq!(blocks(&out.map), busy_expected());
    check_dest(&out.map, src.data(), &sink.data);
    let passes: Vec<(Phase, u32)> = out
        .events
        .iter()
        .filter(|e| e.kind == EventKind::PassStarted)
        .map(|e| (e.progress.phase, e.progress.pass))
        .collect();
    assert_eq!(
        passes,
        [
            (Phase::Copying, 1),
            (Phase::Copying, 2),
            (Phase::Copying, 3),
            (Phase::Trimming, 1),
            (Phase::Sweeping, 1),
            (Phase::Scraping, 1),
            (Phase::Retrying, 1),
            (Phase::Retrying, 2),
            (Phase::Retrying, 3),
        ]
    );
    assert!(out.progress.slow_reads > 0);
    assert_eq!(out.events.first().unwrap().kind, EventKind::RunStarted);
    assert_eq!(out.events.last().unwrap().kind, EventKind::RunFinished);
    // Periodic saves happened (virtual time passes in the slow area) and every
    // saved mapfile round-trips through the parser.
    assert!(out.store.saves.len() > passes.len() + 1);
    for m in &out.store.saves {
        assert_eq!(&Mapfile::parse(&m.to_canonical_string()).unwrap(), m);
    }
}

/// Interrupt after every possible number of reads, resume from the saved
/// mapfile, and require the same final map and image as an uninterrupted run.
fn interrupt_everywhere(o: &RescueOptions) {
    let clock = VirtualClock::default();
    let mut base_src = busy_source(Some(&clock));
    let mut base_sink = MemSink::default();
    let base = run_with(
        &mut base_src,
        &mut base_sink,
        None,
        o,
        &AtomicBool::new(false),
        &clock,
    )
    .unwrap();
    assert_eq!(blocks(&base.map), busy_expected());
    let total = base_src.reads().len();
    let mut phases = BTreeSet::new();
    for k in 1..total {
        let clock = VirtualClock::default();
        let mut src = busy_source(Some(&clock));
        let stop = Arc::new(AtomicBool::new(false));
        src.stop_after(k, stop.clone());
        let mut sink = MemSink::default();
        let first = run_with(&mut src, &mut sink, None, o, &stop, &clock).unwrap();
        assert_eq!(first.end, RunEnd::Interrupted, "k={k}");
        assert_eq!(src.reads().len(), k, "stopped right after read {k}");
        let text = first.store.last().unwrap().to_canonical_string();
        assert!(text.contains("# Interrupted by user\n"), "{text}");
        let saved = Mapfile::parse(&text).unwrap();
        phases.insert(format!(
            "{:?}{}",
            saved.current.phase,
            saved.current.pass.unwrap()
        ));
        src.clear_stop();
        let second = run_with(
            &mut src,
            &mut sink,
            Some(&saved),
            o,
            &AtomicBool::new(false),
            &clock,
        )
        .unwrap();
        assert_eq!(second.end, RunEnd::Finished, "k={k}");
        assert_eq!(blocks(&second.map), blocks(&base.map), "k={k}");
        assert_eq!(sink.data, base_sink.data, "k={k}");
    }
    // Interruptions landed in every phase and every copying pass that ran.
    for p in [
        "Copying1",
        "Copying2",
        "Copying3",
        "Trimming1",
        "Sweeping1",
        "Scraping1",
        "Retrying1",
    ] {
        assert!(phases.contains(p), "no interruption in {p}: {phases:?}");
    }
}

#[test]
fn resume_after_interruption_at_every_read() {
    interrupt_everywhere(&busy_opts());
}

#[test]
fn reverse_passes_reach_the_same_result() {
    let o = RescueOptions {
        reverse: true,
        ..busy_opts()
    };
    let clock = VirtualClock::default();
    let mut src = busy_source(Some(&clock));
    let mut sink = MemSink::default();
    let out = run_with(
        &mut src,
        &mut sink,
        None,
        &o,
        &AtomicBool::new(false),
        &clock,
    )
    .unwrap();
    assert_eq!(blocks(&out.map), busy_expected());
    check_dest(&out.map, src.data(), &sink.data);
    // Pass 1 ran backwards: its first read is the last cluster.
    assert_eq!(src.reads()[0].pos, SIZE as u64 - 8192);
    let first_pass = out
        .events
        .iter()
        .find(|e| e.kind == EventKind::PassStarted)
        .unwrap();
    assert_eq!(
        first_pass.progress.direction,
        drivesalvage_image::Direction::Backwards
    );
    interrupt_everywhere(&o);
}

#[test]
fn unidirectional_and_no_skip() {
    for o in [
        RescueOptions {
            unidirectional: true,
            ..busy_opts()
        },
        RescueOptions {
            unidirectional: true,
            skip_initial: Some(0),
            min_read_rate: None,
            ..busy_opts()
        },
    ] {
        let clock = VirtualClock::default();
        let mut src = busy_source(Some(&clock));
        let mut sink = MemSink::default();
        let out = run_with(
            &mut src,
            &mut sink,
            None,
            &o,
            &AtomicBool::new(false),
            &clock,
        )
        .unwrap();
        assert_eq!(blocks(&out.map), busy_expected());
        assert!(out
            .events
            .iter()
            .all(|e| e.progress.direction == drivesalvage_image::Direction::Forwards));
    }
}

#[test]
fn domain_limits_reads() {
    // A span, and an unaligned one.
    for (d0, d1) in [(100 * SS, 900 * SS), (1000, 5000)] {
        let mut src = FaultSource::new(SIZE, 512)
            .bad(2 * SS, SS)
            .bad(50 * SS, SS)
            .bad(500 * SS, 10 * SS)
            .bad(1500 * SS, SS);
        let o = RescueOptions {
            domain: Some(Domain::span(d0, Some(d1 - d0), SIZE as u64)),
            ..opts()
        };
        let (out, sink) = run(&mut src, &o);
        for r in src.reads() {
            assert!(
                r.pos >= d0 && r.pos + r.len as u64 <= d1,
                "read {r:?} outside [{d0}, {d1})"
            );
        }
        let m = &out.map;
        for b in &m.blocks {
            if b.end() <= d0 || b.pos >= d1 {
                assert_eq!(b.status, BlockStatus::NonTried, "{b:?}");
            }
        }
        // Inside the domain: finished except the bad sectors.
        for s in 0..SIZE as u64 / SS {
            let (p, e) = (s * SS, s * SS + SS);
            let (a, z) = (p.max(d0), e.min(d1));
            if a >= z {
                continue;
            }
            let bad = [2, 50, 1500].contains(&s) || (500..510).contains(&s);
            let want = if bad {
                BlockStatus::BadSector
            } else {
                BlockStatus::Finished
            };
            for x in [a, z - 1] {
                let b = m.blocks.iter().find(|b| b.pos <= x && x < b.end()).unwrap();
                assert_eq!(b.status, want, "byte {x}");
            }
        }
        check_dest(m, src.data(), &sink.data);
        assert_eq!(out.progress.domain_size, d1 - d0);
    }
}

#[test]
fn domain_mapfile_restricts_to_its_finished_blocks() {
    let dm = Mapfile::parse(
        "0 + 1\n0 0x10000 ?\n0x10000 0x8000 +\n0x18000 0x40000 -\n0x58000 0x2000 +\n\
         0x5A000 0xA6000 ?\n",
    )
    .unwrap();
    let dom = Domain::from_finished(&dm);
    assert_eq!(dom.ranges(), [(0x10000, 0x18000), (0x58000, 0x5A000)]);
    let mut src = FaultSource::new(SIZE, 512);
    let (out, _) = run(
        &mut src,
        &RescueOptions {
            domain: Some(dom.clone()),
            ..opts()
        },
    );
    assert!(src
        .reads()
        .iter()
        .all(|r| dom.contains(r.pos) && dom.contains(r.pos + r.len as u64 - 1)));
    assert_eq!(
        blocks(&out.map),
        [
            (0, 0x10000, '?'),
            (0x10000, 0x8000, '+'),
            (0x18000, 0x40000, '?'),
            (0x58000, 0x2000, '+'),
            (0x5A000, SIZE as u64 - 0x5A000, '?'),
        ]
    );
}

#[test]
fn resumes_a_gnu_style_mapfile_without_rereading_finished_areas() {
    // Laid out as GNU ddrescue writes it, interrupted while trimming.
    let text = "# Mapfile. Created by GNU ddrescue version 1.30\n\
                # Command line: ddrescue /dev/sdx disk.img disk.map\n\
                # Start time:   2026-12-19 10:00:00\n\
                # Current time: 2026-12-19 10:05:00\n\
                # Trimming failed blocks... (forwards)\n\
                # current_pos  current_status  current_pass\n\
                0x00032000     *               1\n\
                #      pos        size  status\n\
                0x00000000  0x00032000  +\n\
                0x00032000  0x00002000  *\n\
                0x00034000  0x00050000  +\n\
                0x00084000  0x0007C000  ?\n";
    let gnu = Mapfile::parse(text).unwrap();
    let mut src = FaultSource::new(SIZE, 512).bad(0x32000 + 3 * SS, SS);
    let mut sink = MemSink::default();
    let out = run_with(
        &mut src,
        &mut sink,
        Some(&gnu),
        &opts(),
        &AtomicBool::new(false),
        &VirtualClock::default(),
    )
    .unwrap();
    for r in src.reads() {
        let (s, e) = (r.pos, r.pos + r.len as u64);
        assert!(
            (0x32000..=0x34000).contains(&s) && e <= 0x34000 || s >= 0x84000,
            "re-read a finished area: {r:?}"
        );
    }
    let bad = sectors((0x32000 / SS + 3)..(0x32000 / SS + 4));
    assert_eq!(blocks(&out.map), expect_bad(SIZE as u64, &bad));
}

#[test]
fn mapfile_larger_than_source_is_refused() {
    let m = Mapfile::parse("0 + 1\n0 0x200000 +\n").unwrap();
    let mut src = FaultSource::new(SIZE, 512);
    let r = run_with(
        &mut src,
        &mut MemSink::default(),
        Some(&m),
        &opts(),
        &AtomicBool::new(false),
        &VirtualClock::default(),
    );
    assert!(matches!(r, Err(RescueError::Setup(_))));
    assert!(src.reads().is_empty());
}

/// A source that dies (the device disappears) after `n` reads.
struct Dying {
    inner: FaultSource,
    n: usize,
}

impl BlockSource for Dying {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        if self.inner.reads().len() >= self.n {
            return Err(ReadError::Fatal(io::Error::from_raw_os_error(19)));
        }
        self.inner.read_at(pos, buf)
    }
}

#[test]
fn fatal_error_stops_and_saves_the_map() {
    let mut src = Dying {
        inner: FaultSource::new(SIZE, 512),
        n: 10,
    };
    let mut store = MemMapStore::default();
    let mut sink = MemSink::default();
    let clock = VirtualClock::default();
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
        Err(RescueError::Source { pos, .. }) => assert_eq!(pos, 10 * 8192),
        other => panic!("{other:?}"),
    }
    let saved = store.last().unwrap();
    assert_eq!(
        blocks(saved),
        [
            (0, 10 * 8192, '+'),
            (10 * 8192, SIZE as u64 - 10 * 8192, '?')
        ]
    );
    assert_eq!(saved.current.phase, Phase::Copying);
}

#[test]
fn sparse_output_skips_zero_blocks() {
    let mut data = pattern(SIZE);
    data[100_000..600_000].fill(0);
    let mut src = FaultSource::with_data(data.clone(), 512);
    let mut sink = MemSink::default();
    let o = RescueOptions {
        sparse: true,
        ..opts()
    };
    let out = run_with(
        &mut src,
        &mut sink,
        None,
        &o,
        &AtomicBool::new(false),
        &VirtualClock::default(),
    )
    .unwrap();
    assert_eq!(blocks(&out.map), [(0, SIZE as u64, '+')]);
    assert_eq!(sink.data, data);
    assert!(sink.writes < SIZE / 8192 - 50, "{} writes", sink.writes);

    // All-zero tail: the destination is still extended to full length.
    let mut data = pattern(SIZE);
    data[SIZE / 2..].fill(0);
    let mut src = FaultSource::with_data(data.clone(), 512);
    let tmp = TempDir::new("sparse");
    let mut f = fs::File::create(tmp.join("img")).unwrap();
    let mut store = MemMapStore::default();
    rescue(
        Rescue {
            source: &mut src,
            sink: &mut f,
            store: &mut store,
            observer: &mut (),
            clock: &VirtualClock::default(),
            stop: &AtomicBool::new(false),
        },
        None,
        &o,
    )
    .unwrap();
    assert_eq!(fs::read(tmp.join("img")).unwrap(), data);
}

/// The O_ACCMODE bits of an open descriptor, from /proc/self/fdinfo.
fn access_mode(fd: i32) -> u32 {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
    let flags = info
        .lines()
        .find_map(|l| l.strip_prefix("flags:"))
        .unwrap()
        .trim();
    u32::from_str_radix(flags, 8).unwrap() & 3
}

#[test]
fn real_files_source_untouched_and_mapfile_in_gnu_layout() {
    let tmp = TempDir::new("files");
    let data = pattern(300_000); // not a multiple of 512
    let src_path = tmp.join("source.img");
    fs::write(&src_path, &data).unwrap();
    let before = fs::metadata(&src_path).unwrap();
    for direct in [false, true] {
        let dest = tmp.join(&format!("dest-{direct}.img"));
        let map_path = tmp.join(&format!("dest-{direct}.map"));
        let mut src = PreadSource::open(&src_path, 512, direct).unwrap();
        assert_eq!(
            access_mode(src.as_fd().as_raw_fd()),
            0,
            "source must be O_RDONLY"
        );
        assert_eq!(src.size(), data.len() as u64);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&dest)
            .unwrap();
        let mut store = AtomicMapfile::new(&map_path);
        let r = rescue(
            Rescue {
                source: &mut src,
                sink: &mut f,
                store: &mut store,
                observer: &mut (),
                clock: &drivesalvage_image::MonotonicClock::default(),
                stop: &AtomicBool::new(false),
            },
            None,
            &RescueOptions {
                command_line: "drivesalvage image source.img dest.img dest.map".into(),
                ..RescueOptions::default()
            },
        )
        .unwrap();
        assert_eq!(r.end, RunEnd::Finished);
        assert_eq!(fs::read(&dest).unwrap(), data);
        assert!(!store.tmp_path().exists());
        let text = fs::read_to_string(&map_path).unwrap();
        check_gnu_layout(&text);
        let parsed = Mapfile::parse(&text).unwrap();
        assert_eq!(
            parsed.blocks,
            [Block {
                pos: 0,
                size: data.len() as u64,
                status: BlockStatus::Finished
            }]
        );
        assert_eq!(parsed.current.phase, Phase::Finished);
        assert_eq!(parsed.current.pass, Some(1));
    }
    let after = fs::metadata(&src_path).unwrap();
    assert_eq!(fs::read(&src_path).unwrap(), data);
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        (
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec()
        ),
        (
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec()
        ),
        "the source was modified"
    );
}

fn is_hex_num(s: &str) -> bool {
    s.strip_prefix("0x").is_some_and(|h| {
        h.len() >= 8
            && h.chars()
                .all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c))
    })
}

/// The layout GNU ddrescue writes (manual chapter 8): five heading comments, the
/// two column headers, the status line and hexadecimal block lines.
fn check_gnu_layout(text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("# Mapfile. Created by drivesalvage version "));
    assert!(lines[1].starts_with("# Command line: drivesalvage image"));
    for (i, head) in [(2, "# Start time:   "), (3, "# Current time: ")] {
        let t = lines[i].strip_prefix(head).unwrap();
        let b = t.as_bytes();
        assert!(
            t.len() == 19 && b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':',
            "{t}"
        );
    }
    assert_eq!(lines[4], "# Finished");
    assert_eq!(lines[5], "# current_pos  current_status  current_pass");
    let st: Vec<&str> = lines[6].split("     ").collect();
    assert!(is_hex_num(st[0]), "{}", lines[6]);
    assert_eq!(&lines[6][st[0].len()..], "     +               1");
    assert_eq!(lines[7], "#      pos        size  status");
    for l in &lines[8..] {
        let f: Vec<&str> = l.split("  ").collect();
        assert_eq!(f.len(), 3, "{l}");
        assert!(is_hex_num(f[0]) && is_hex_num(f[1]), "{l}");
        assert!(BlockStatus::from_char(f[2].chars().next().unwrap()).is_some());
    }
}

#[test]
fn atomic_mapfile_refuses_a_non_regular_temp_path() {
    let tmp = TempDir::new("atomic");
    let mut store = AtomicMapfile::new(tmp.join("m.map"));
    fs::create_dir(store.tmp_path()).unwrap();
    let m = Mapfile::parse("0 ? 1\n0 0x200 ?\n").unwrap();
    use drivesalvage_image::engine::MapStore;
    assert!(store.save(&m).is_err());
    assert!(!tmp.join("m.map").exists());
    fs::remove_dir(store.tmp_path()).unwrap();
    store.save(&m).unwrap();
    assert_eq!(
        fs::read_to_string(tmp.join("m.map")).unwrap(),
        m.to_canonical_string()
    );
}

#[test]
fn progress_is_reported_and_serialisable() {
    let clock = VirtualClock::default();
    let mut src = busy_source(Some(&clock));
    let mut sink = MemSink::default();
    let mut store = MemMapStore::default();
    let mut rec = Rec::default();
    let o = RescueOptions {
        progress_interval: Duration::from_micros(100),
        ..busy_opts()
    };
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
        &o,
    )
    .unwrap();
    assert!(rec.progress > 10);
    let v = serde_json::to_value(&r.progress).unwrap();
    assert_eq!(v["phase"], "finished");
    assert_eq!(v["domain_size"], SIZE as u64);
    assert_eq!(v["bad_areas"], 4);
    assert!(v["average_rate"].as_f64().unwrap() > 0.0);
    let e = serde_json::to_value(&rec.events[1]).unwrap();
    assert_eq!(e["kind"], "pass-started");
    assert_eq!(e["progress"]["direction"], "forwards");
}
