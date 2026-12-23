// SPDX-License-Identifier: GPL-3.0-or-later
//! Demo backend: made-up drives, a made-up scratched DVD and a simulated
//! backup with a live map, for screenshots, the gallery and tests. It never
//! opens a device or writes a file.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::{Backend, BackupRequest, DiscInfo, DriveInfo, Event, Outcome, Progress};
use crate::map::{Cell, SectorMap};

/// Sectors of the demo DVD (4.38 GB).
pub const DEMO_BLOCKS: u64 = 2_138_880;

/// The demo drives: a drive with the scratched DVD, an empty one, and (when
/// `three`) a third that needs attention.
#[derive(Debug, Clone)]
pub struct DemoBackend {
    /// Pause between simulated reads (0 for tests).
    pub delay: Duration,
    /// Simulated sectors per progress step.
    pub chunk: u64,
}

impl Default for DemoBackend {
    fn default() -> Self {
        DemoBackend {
            delay: Duration::from_millis(40),
            chunk: DEMO_BLOCKS / 400,
        }
    }
}

pub fn demo_drives() -> Vec<DriveInfo> {
    vec![
        DriveInfo {
            device: "/dev/sr1".into(),
            vendor: "DSTEST".into(),
            model: "Virtual BD-RE".into(),
        },
        DriveInfo {
            device: "/dev/sr2".into(),
            vendor: "DSTEST".into(),
            model: "Virtual DVD-RW".into(),
        },
    ]
}

pub fn demo_disc() -> DiscInfo {
    DiscInfo {
        device: "/dev/sr1".into(),
        label: "HOLIDAY_2024".into(),
        kind: "dvd",
        profile: "DVD-R".into(),
        blocks: DEMO_BLOCKS,
        sector_size: 2048,
        sessions: 1,
        status: "finalized".into(),
    }
}

/// The scratches of the demo disc: a radial scratch crossing many tracks
/// (short runs at a regular spacing), a damaged area near the edge, and a
/// few single sectors.
pub fn demo_damage() -> Vec<Range<u64>> {
    let mut v = Vec::new();
    let mut lba = 310_000;
    while lba < 900_000 {
        v.push(lba..lba + 12 + (lba % 7));
        lba += 23_000 + (lba % 4_000);
    }
    v.push(1_402_000..1_409_500);
    v.push(1_910_000..1_925_000);
    v.push(2_030_000..2_030_064);
    for s in [55_555, 777_777, 1_234_567] {
        v.push(s..s + 1);
    }
    v
}

/// Which demo sectors a retry can read: most of the scratch, not the edge.
fn recoverable(r: &Range<u64>) -> bool {
    r.end - r.start < 64 || r.start == 1_402_000
}

/// The file report of the demo disc: `disc files --json` shape, made up.
pub fn demo_report(damaged: bool) -> Value {
    let mut entries = vec![
        json!({"path":"/DCIM","kind":"directory","status":"intact"}),
        json!({"path":"/VIDEO","kind":"directory","status":"intact"}),
        json!({"path":"/README.TXT","kind":"file","size":2_211,"status":"intact"}),
    ];
    for i in 0..48u64 {
        let bad = damaged && (i == 17 || i == 31);
        entries.push(if bad {
            json!({"path":format!("/DCIM/IMG_{:04}.JPG", 4100 + i),"kind":"file","size":3_400_000 + i * 7_919,"status":"damaged","bad_bytes":24_576,"bad_byte_ranges":[{"start":1_310_720,"end":1_335_296}]})
        } else {
            json!({"path":format!("/DCIM/IMG_{:04}.JPG", 4100 + i),"kind":"file","size":3_400_000 + i * 7_919,"status":"intact"})
        });
    }
    for (i, name) in ["BEACH", "HARBOUR", "HIKE", "SUNSET"].iter().enumerate() {
        let bad = damaged && i == 2;
        entries.push(if bad {
            json!({"path":format!("/VIDEO/{name}.MP4"),"kind":"file","size":690_000_000 + i as u64 * 1_000_003,"status":"damaged","bad_bytes":30_720_000,"bad_byte_ranges":[{"start":120_000_000,"end":150_720_000}]})
        } else {
            json!({"path":format!("/VIDEO/{name}.MP4"),"kind":"file","size":690_000_000 + i as u64 * 1_000_003,"status":"intact"})
        });
    }
    let damaged_n = if damaged { 3 } else { 0 };
    json!({
        "listing": {"file_system": "ISO 9660 + Joliet"},
        "summary": {
            "intact_files": 53 - damaged_n,
            "damaged_files": damaged_n,
            "bad_bytes_in_files": if damaged { 30_769_152 } else { 0 },
            "unknown_files": 0,
            "lost_areas": 0,
            "unreadable_directories": 0
        },
        "entries": entries
    })
}

/// Plays a backup of the demo disc into `emit`, up to `until` (0..1 of the
/// whole job). Returns the map so far.
pub fn simulate(
    passes: u32,
    until: f64,
    chunk: u64,
    delay: Duration,
    stop: &AtomicBool,
    emit: &mut dyn FnMut(Event),
) -> Option<SectorMap> {
    let passes = passes.max(1);
    let damage = demo_damage();
    let mut map = SectorMap::new(0..DEMO_BLOCKS, 2048);
    emit(Event::MapReset(map.clone()));
    emit(Event::Step("Read disc".into()));
    emit(Event::Log("▸ Initialize project".into()));
    emit(Event::Log("▸ Read disc".into()));
    emit(Event::Log(format!(
        "pass 1: forward read of {} sectors",
        crate::human::count(DEMO_BLOCKS)
    )));
    let chunk = chunk.max(1);
    let stop_at = (until.clamp(0.0, 1.0) * DEMO_BLOCKS as f64) as u64;
    let mut failed = 0;
    let mut lba = 0;
    while lba < DEMO_BLOCKS {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if lba >= stop_at && until < 1.0 {
            return Some(map);
        }
        let end = (lba + chunk).min(DEMO_BLOCKS);
        let mut deltas = vec![(lba..end, Cell::Good)];
        map.set(lba..end, Cell::Good);
        for d in damage.iter().filter(|d| d.start < end && d.end > lba) {
            let r = d.start.max(lba)..d.end.min(end);
            let c = if passes > 1 { Cell::Pending } else { Cell::Bad };
            failed += r.end - r.start;
            map.set(r.clone(), c);
            deltas.push((r.clone(), c));
            if r.end - r.start < 100 {
                emit(Event::Log(format!(
                    "pass 1: LBA {} unreadable (sense 3/11/05)",
                    r.start
                )));
            } else {
                emit(Event::Log(format!(
                    "pass 1: LBA {}–{} unreadable, skipped ahead",
                    r.start,
                    r.end - 1
                )));
            }
        }
        emit(Event::Map(deltas));
        let speed_sectors = 5_300.0;
        emit(Event::Progress(Progress {
            pass: 1,
            passes,
            done: end,
            total: DEMO_BLOCKS,
            failed,
            bytes_per_s: speed_sectors * 2048.0,
            eta_s: (DEMO_BLOCKS - end) as f64 / speed_sectors,
            lba: Some(end - 1),
        }));
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        lba = end;
    }
    if passes > 1 {
        emit(Event::Log(format!(
            "pass 2: retrying {} sectors",
            crate::human::count(failed)
        )));
        let total = failed;
        let mut done = 0;
        for d in &damage {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let c = if recoverable(d) {
                Cell::Recovered
            } else {
                Cell::Bad
            };
            map.set(d.clone(), c);
            done += d.end - d.start;
            if c == Cell::Recovered {
                failed -= d.end - d.start;
            }
            emit(Event::Map(vec![(d.clone(), c)]));
            emit(Event::Progress(Progress {
                pass: 2,
                passes,
                done,
                total,
                failed,
                bytes_per_s: 90.0 * 2048.0,
                eta_s: (total - done) as f64 / 90.0,
                lba: Some(d.start),
            }));
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        emit(Event::Log(format!(
            "pass 2 done: {} sectors still unreadable",
            crate::human::count(failed)
        )));
    }
    Some(map)
}

/// The outcome of a finished demo backup.
pub fn demo_outcome(map: SectorMap, folder: &Path) -> Outcome {
    let failed = map.counts()[Cell::Bad.index()];
    let report = demo_report(failed > 0);
    let s = &report["summary"];
    let n = |k: &str| s[k].as_u64().unwrap_or(0);
    let clean = n("damaged_files") == 0 && n("unknown_files") == 0 && n("lost_areas") == 0;
    // The verdict in appcore's words, as a real backup says it.
    let verdict = if clean {
        format!(
            "All {} files intact{}",
            n("intact_files"),
            drivesalvage_appcore::clean_note(failed, None)
        )
    } else {
        drivesalvage_appcore::damage_verdict(&drivesalvage_appcore::Tally {
            damaged: n("damaged_files"),
            missing_bytes: n("bad_bytes_in_files"),
            unknown: n("unknown_files"),
            lost_areas: n("lost_areas"),
            failed,
            previous: None,
        })
    };
    Outcome {
        failed,
        sectors: DEMO_BLOCKS,
        clean,
        verdict,
        folder: folder.to_owned(),
        image: Some(folder.join("HOLIDAY_2024.iso")),
        report: Some(report),
        map: Some(map),
        seconds: 1_042.0,
        map_file: Some(folder.join("HOLIDAY_2024.map")),
        session_start: None,
        raw_first_lba: None,
        extracted: Some(folder.join("files")).filter(|p| p.is_dir()),
    }
}

impl Backend for DemoBackend {
    fn drives(&self) -> Vec<DriveInfo> {
        demo_drives()
    }

    fn probe(&self, device: &Path) -> Result<DiscInfo, String> {
        if device == Path::new("/dev/sr1") {
            Ok(demo_disc())
        } else {
            Err("Insert a disc".into())
        }
    }

    fn run(&self, req: &BackupRequest, stop: &Arc<AtomicBool>, emit: &mut dyn FnMut(Event)) {
        let folder = req
            .project
            .parent()
            .map(Path::to_owned)
            .unwrap_or_else(|| PathBuf::from("/demo"));
        let result = match simulate(req.passes, 1.0, self.chunk, self.delay, stop, emit) {
            Some(map) => {
                emit(Event::Step("File report".into()));
                Ok(demo_outcome(map, &folder))
            }
            None => Err("Cancelled; the project keeps everything read so far".into()),
        };
        emit(Event::Finished(result));
    }

    fn eject(&self, _device: &Path) -> Result<String, String> {
        Ok("Disc ejected".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_demo_backup_ends_with_damage() {
        let b = DemoBackend {
            delay: Duration::ZERO,
            chunk: DEMO_BLOCKS / 50,
        };
        let req = BackupRequest {
            project: "/demo/job/disc.dsr".into(),
            label: "HOLIDAY_2024".into(),
            device: "/dev/sr1".into(),
            read: true,
            extract: true,
            passes: 3,
        };
        let mut events = Vec::new();
        b.run(&req, &Arc::new(AtomicBool::new(false)), &mut |e| {
            events.push(e)
        });
        let Some(Event::Finished(Ok(o))) = events.last() else {
            panic!("no outcome");
        };
        assert!(!o.clean);
        assert_eq!(o.failed, 15_000 + 64);
        assert!(o.verdict.contains("3 files damaged"), "{}", o.verdict);
        let stop = Arc::new(AtomicBool::new(true));
        let mut events = Vec::new();
        b.run(&req, &stop, &mut |e| events.push(e));
        assert!(matches!(events.last(), Some(Event::Finished(Err(_)))));
    }
}
