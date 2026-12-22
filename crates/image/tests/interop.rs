// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability with GNU ddrescue, on regular files only.
//!
//! GNU ddrescue's `--test-mode=FILE` (manual chapter 6) treats every block not
//! marked finished in FILE as a read error, so the same bad sectors can be
//! simulated for both programs: GNU ddrescue reads the image file through its
//! test map, and this engine reads the same bytes through a [`FaultSource`] with
//! the same bad sectors.
//!
//! - GNU ddrescue rescues to completion; this engine parses its mapfile, agrees
//!   on the result and finds nothing left to read.
//! - This engine is interrupted in each phase; GNU ddrescue resumes from the
//!   mapfile it saved and completes the same image.
//! - GNU ddrescue stops early (copying pass 1 only, or after two read errors);
//!   this engine resumes from its mapfile and completes the image.
//!
//! The tests skip themselves (with a message) when `ddrescue` is not on PATH.
//! They run the program only on files in a temporary directory.
//!
//! Provenance: our own tests; GNU ddrescue is run as a black-box oracle (its
//! manual describes --test-mode).

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use drivesalvage_image::engine::VirtualClock;
use drivesalvage_image::fault::{pattern, FaultSource, ReadRecord};
use drivesalvage_image::{
    rescue, AtomicMapfile, Block, BlockStatus, CurrentStatus, Mapfile, Phase, Rescue,
    RescueOptions, RunEnd,
};

use common::TempDir;

const SS: u64 = 512;
const SIZE: usize = 1 << 20;

fn have_ddrescue() -> bool {
    let ok = Command::new("ddrescue")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("GNU ddrescue not found on PATH; skipping the interop test");
    }
    ok
}

/// Bad sectors. None at the very end: GNU ddrescue's test mode truncates the
/// input to the end of the last finished block of the test map, so a bad last
/// sector would be outside its domain.
fn bad_set() -> BTreeSet<u64> {
    [100u64, 400, 450, 1000, 2040]
        .into_iter()
        .chain(600..640)
        .chain(1200..1300)
        .collect()
}

/// `+` everywhere except the bad sectors, merged.
fn expected(bad: &BTreeSet<u64>) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    for s in 0..SIZE as u64 / SS {
        let status = if bad.contains(&s) {
            BlockStatus::BadSector
        } else {
            BlockStatus::Finished
        };
        match out.last_mut() {
            Some(l) if l.status == status => l.size += SS,
            _ => out.push(Block {
                pos: s * SS,
                size: SS,
                status,
            }),
        }
    }
    out
}

struct Case {
    tmp: TempDir,
    data: Vec<u8>,
    bad: BTreeSet<u64>,
}

impl Case {
    fn new(tag: &str) -> Case {
        let tmp = TempDir::new(tag);
        let data = pattern(SIZE);
        fs::write(tmp.join("source.img"), &data).unwrap();
        let bad = bad_set();
        // The test map for GNU ddrescue: finished = readable.
        let test_map = Mapfile::from_blocks(
            CurrentStatus {
                pos: 0,
                phase: Phase::Finished,
                pass: Some(1),
            },
            expected(&bad),
        )
        .unwrap();
        fs::write(tmp.join("test.map"), test_map.to_canonical_string()).unwrap();
        Case { tmp, data, bad }
    }

    fn source(&self) -> FaultSource {
        let mut s = FaultSource::with_data(self.data.clone(), 512);
        for b in &self.bad {
            s = s.bad(b * SS, SS);
        }
        s
    }

    /// Run GNU ddrescue in test mode on `img` / `map`, with extra options.
    fn gnu(&self, img: &str, map: &str, extra: &[&str]) -> std::process::ExitStatus {
        let out = Command::new("ddrescue")
            .current_dir(self.tmp.path())
            .args(["-q", "-b512", "--test-mode=test.map"])
            .args(extra)
            .args(["source.img", img, map])
            .output()
            .expect("run ddrescue");
        eprintln!(
            "ddrescue {extra:?}: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        out.status
    }

    /// Run this engine on `img` / `map` (resuming from `map` when it exists),
    /// stopping after `stop_after` reads if given.
    fn ours(
        &self,
        img: &str,
        map: &str,
        stop_after: Option<usize>,
    ) -> (RunEnd, Mapfile, Vec<ReadRecord>) {
        let mut src = self.source();
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(k) = stop_after {
            src.stop_after(k, stop.clone());
        }
        let map_path = self.tmp.join(map);
        let initial = map_path.exists().then(|| Mapfile::load(&map_path).unwrap());
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.tmp.join(img))
            .unwrap();
        let mut store = AtomicMapfile::new(&map_path);
        let r = rescue(
            Rescue {
                source: &mut src,
                sink: &mut f,
                store: &mut store,
                observer: &mut (),
                clock: &VirtualClock::default(),
                stop: &stop,
            },
            initial.as_ref(),
            &RescueOptions {
                cluster_sectors: 16,
                command_line: "interop test".into(),
                ..RescueOptions::default()
            },
        )
        .unwrap();
        (r.end, r.map, src.reads().to_vec())
    }

    /// The image agrees with the source wherever `map` says finished.
    fn check_image(&self, img: &str, map: &Mapfile) {
        let got = fs::read(self.tmp.join(img)).unwrap();
        for b in map
            .blocks
            .iter()
            .filter(|b| b.status == BlockStatus::Finished)
        {
            let (s, e) = (b.pos as usize, b.end() as usize);
            assert!(e <= got.len(), "{img} too short for {b:?}");
            assert!(got[s..e] == self.data[s..e], "{img} differs in {b:?}");
        }
    }

    fn load(&self, map: &str) -> Mapfile {
        Mapfile::load(&self.tmp.join(map)).unwrap()
    }
}

#[test]
fn gnu_complete_then_native_resume_finds_nothing_to_do() {
    if !have_ddrescue() {
        return;
    }
    let c = Case::new("gnu-full");
    assert!(c.gnu("gnu.img", "gnu.map", &[]).success());
    let gnu = c.load("gnu.map");
    assert_eq!(gnu.blocks, expected(&c.bad), "GNU ddrescue's result");
    assert_eq!(gnu.current.phase, Phase::Finished);
    c.check_image("gnu.img", &gnu);

    // Our engine resumes GNU's mapfile: nothing is left to read.
    let mut src = c.source();
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(c.tmp.join("gnu.img"))
        .unwrap();
    let mut store = AtomicMapfile::new(c.tmp.join("gnu.map"));
    let r = rescue(
        Rescue {
            source: &mut src,
            sink: &mut f,
            store: &mut store,
            observer: &mut (),
            clock: &VirtualClock::default(),
            stop: &AtomicBool::new(false),
        },
        Some(&gnu),
        &RescueOptions::default(),
    )
    .unwrap();
    assert_eq!(r.end, RunEnd::Finished);
    assert!(src.reads().is_empty(), "re-read: {:?}", src.reads());
    assert_eq!(r.map.blocks, gnu.blocks);

    // And our own uninterrupted run agrees with GNU ddrescue exactly.
    let (end, ours, _) = c.ours("ours.img", "ours.map", None);
    assert_eq!(end, RunEnd::Finished);
    assert_eq!(ours.blocks, gnu.blocks);
    assert_eq!(
        fs::read(c.tmp.join("ours.img")).unwrap(),
        fs::read(c.tmp.join("gnu.img")).unwrap()
    );
}

#[test]
fn gnu_resumes_our_interrupted_mapfiles_in_every_phase() {
    if !have_ddrescue() {
        return;
    }
    let c = Case::new("native-then-gnu");
    // Find, for each phase, the first read count at which an interruption
    // lands there (in-memory runs: cheap).
    let mut total = c.source();
    {
        let mut sink = drivesalvage_image::engine::MemSink::default();
        let mut store = drivesalvage_image::engine::MemMapStore::default();
        rescue(
            Rescue {
                source: &mut total,
                sink: &mut sink,
                store: &mut store,
                observer: &mut (),
                clock: &VirtualClock::default(),
                stop: &AtomicBool::new(false),
            },
            None,
            &RescueOptions {
                cluster_sectors: 16,
                ..RescueOptions::default()
            },
        )
        .unwrap();
    }
    let n = total.reads().len();
    let mut picks: Vec<(String, usize)> = Vec::new();
    for k in 1..n {
        let mut src = c.source();
        let stop = Arc::new(AtomicBool::new(false));
        src.stop_after(k, stop.clone());
        let mut sink = drivesalvage_image::engine::MemSink::default();
        let mut store = drivesalvage_image::engine::MemMapStore::default();
        rescue(
            Rescue {
                source: &mut src,
                sink: &mut sink,
                store: &mut store,
                observer: &mut (),
                clock: &VirtualClock::default(),
                stop: &stop,
            },
            None,
            &RescueOptions {
                cluster_sectors: 16,
                ..RescueOptions::default()
            },
        )
        .unwrap();
        let cur = store.last().unwrap().current;
        let tag = format!("{:?}{}", cur.phase, cur.pass.unwrap());
        if !picks.iter().any(|(t, _)| *t == tag) {
            picks.push((tag, k));
        }
    }
    let tags: Vec<&str> = picks.iter().map(|(t, _)| t.as_str()).collect();
    for want in [
        "Copying1",
        "Copying2",
        "Trimming1",
        "Sweeping1",
        "Scraping1",
    ] {
        assert!(tags.contains(&want), "{tags:?}");
    }
    for (tag, k) in &picks {
        let img = format!("img-{tag}");
        let map = format!("map-{tag}");
        let (end, saved, _) = c.ours(&img, &map, Some(*k));
        assert_eq!(end, RunEnd::Interrupted);
        assert_eq!(c.load(&map), saved, "{tag}: the file holds what was saved");
        assert!(c.gnu(&img, &map, &[]).success(), "{tag}");
        let done = c.load(&map);
        assert_eq!(done.blocks, expected(&c.bad), "{tag}: GNU's final map");
        c.check_image(&img, &done);
    }
}

#[test]
fn native_resumes_gnu_partial_runs() {
    if !have_ddrescue() {
        return;
    }
    let c = Case::new("gnu-then-native");
    for (name, extra) in [
        (
            "cpass1",
            &["--cpass=1", "--no-trim", "--no-sweep", "--no-scrape"][..],
        ),
        ("maxerr", &["--max-read-errors=2"][..]),
    ] {
        let img = format!("{name}.img");
        let map = format!("{name}.map");
        c.gnu(&img, &map, extra);
        let partial = c.load(&map);
        assert_ne!(
            partial.blocks,
            expected(&c.bad),
            "{name}: GNU stopped early"
        );
        let finished_before: Vec<Block> = partial
            .blocks
            .iter()
            .filter(|b| b.status == BlockStatus::Finished)
            .copied()
            .collect();
        let (end, done, reads) = c.ours(&img, &map, None);
        assert_eq!(end, RunEnd::Finished);
        assert_eq!(done.blocks, expected(&c.bad), "{name}");
        c.check_image(&img, &done);
        // GNU's finished areas were trusted, not re-read; the image there is
        // what GNU wrote, and it matches the source (checked above).
        for r in &reads {
            let (s, e) = (r.pos, r.pos + r.len as u64);
            assert!(
                finished_before.iter().all(|b| e <= b.pos || s >= b.end()),
                "{name}: re-read {r:?}"
            );
        }
        // The saved file is in sync with the returned map.
        assert_eq!(c.load(&map).blocks, done.blocks);
    }
}
