// SPDX-License-Identifier: GPL-3.0-or-later
//! The real backend over `drivesalvage-appcore`: backups, retries,
//! re-exports and ejects run through appcore's Disc backup drive worker
//! ([`drivesalvage_appcore::backup`]), the same job the GTK app runs (work
//! log, job index, multi-session CDs, error-correction data per Settings).
//! This module only translates appcore's updates into the page's events.
//!
//! Drives come from sysfs through [`super::sysfs`] with its vendor/device
//! filter, and every command is refused for a device outside that list.
//! The probe is done here rather than with appcore's `Command::Probe`,
//! which falls back to the first drive of the machine when the asked one
//! is gone: under a filter that would touch a drive the user excluded.
//!
//! Provenance: original code over appcore's public API.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::Instant;

use drivesalvage::optical::{self, DriveReport};
use drivesalvage_appcore as core;
use drivesalvage_appcore::backup::{Command, Finished, Message};
use drivesalvage_appcore::sectormap as amap;
use drivesalvage_appcore::Update;

use super::sysfs::{self, Filter};
use super::{Backend, BackupRequest, DiscInfo, DriveInfo, Event, Outcome, Progress};
use crate::map::{Cell, SectorMap};

/// Drives from sysfs, everything else through appcore.
#[derive(Debug, Clone)]
pub struct AppcoreBackend {
    pub filter: Filter,
    pub sys: PathBuf,
    pub udev: PathBuf,
    /// The shared settings file (passes, drive state, error correction);
    /// `None` uses the defaults.
    pub settings: Option<PathBuf>,
}

impl Default for AppcoreBackend {
    fn default() -> Self {
        AppcoreBackend {
            filter: Filter::from_env(),
            sys: PathBuf::from("/sys"),
            udev: PathBuf::from("/run/udev/data"),
            settings: Some(core::settings::path()),
        }
    }
}

/// The disc description of a probe report (appcore decides what can be
/// backed up).
pub fn disc_info(device: &Path, report: &DriveReport, label: String) -> Result<DiscInfo, String> {
    let kind = core::medium(report)?;
    Ok(DiscInfo {
        device: device.to_owned(),
        label,
        kind,
        profile: report
            .configuration
            .as_ref()
            .map(|c| c.current_profile_name.to_owned())
            .filter(|n| !n.is_empty() && n != "none")
            .unwrap_or_else(|| kind.to_uppercase()),
        blocks: report.blocks().unwrap_or(0),
        sector_size: if kind == "cd" { 2352 } else { 2048 },
        sessions: report.disc.as_ref().map_or(1, |d| u32::from(d.sessions)),
        status: report
            .disc
            .as_ref()
            .map(|d| drivesalvage_core::mmc::disc_status_name(d.disc_status).to_owned())
            .unwrap_or_else(|| "unknown".into()),
    })
}

fn cell(c: amap::Cell) -> Cell {
    match c {
        amap::Cell::Good => Cell::Good,
        amap::Cell::Recovered => Cell::Recovered,
        amap::Cell::Untried => Cell::Untried,
        amap::Cell::Pending => Cell::Pending,
        amap::Cell::Bad => Cell::Bad,
        amap::Cell::Gap => Cell::Gap,
    }
}

/// appcore's map as the page's map.
pub fn convert_map(m: &amap::SectorMap) -> SectorMap {
    let mut out = SectorMap::new(m.range(), m.unit_bytes);
    for c in amap::Cell::ALL {
        if c == amap::Cell::Untried {
            continue;
        }
        for r in m.ranges(c) {
            out.set(r, cell(c));
        }
    }
    out.position = m.position;
    out
}

/// Turns appcore's updates of one job into page events. appcore reports
/// progress per pass without the pass number; a pass starts when the count
/// goes back down.
#[derive(Debug)]
pub struct Feed {
    passes: u32,
    pass: u32,
    last_done: u64,
    lba: Option<u64>,
    started: Instant,
}

impl Feed {
    pub fn new(passes: u32) -> Feed {
        Feed {
            passes,
            pass: 0,
            last_done: 0,
            lba: None,
            started: Instant::now(),
        }
    }

    pub fn update(&mut self, u: Update, emit: &mut dyn FnMut(Event)) {
        match u {
            Update::Step(s) => {
                if s == "Read disc" || s.starts_with("Read session") {
                    self.pass = 0;
                    self.last_done = 0;
                }
                emit(Event::Log(format!("▸ {s}")));
                emit(Event::Step(s));
            }
            Update::Progress {
                done,
                total,
                failed,
                speed,
                eta,
            } => {
                if self.pass == 0 || done < self.last_done {
                    self.pass += 1;
                    if self.pass > 1 {
                        emit(Event::Log(format!(
                            "Retry pass {}: {} unreadable sectors to try again",
                            self.pass,
                            crate::human::count(total)
                        )));
                    }
                }
                self.last_done = done;
                emit(Event::Progress(Progress {
                    pass: self.pass,
                    passes: self.passes.max(self.pass),
                    done,
                    total,
                    failed,
                    bytes_per_s: speed,
                    eta_s: eta,
                    lba: self.lba,
                }));
            }
            Update::Fraction(_, line) => emit(Event::Step(line)),
            Update::MapReset(m) => {
                self.lba = m.position;
                emit(Event::MapReset(convert_map(&m)));
            }
            Update::Map(deltas) => {
                if let Some(d) = deltas.last() {
                    self.lba = Some(d.end);
                }
                let n = deltas
                    .iter()
                    .filter(|d| d.cell == amap::Cell::Bad || d.cell == amap::Cell::Pending)
                    .map(|d| d.end - d.start)
                    .sum::<u64>();
                if n > 0 {
                    let first = deltas
                        .iter()
                        .find(|d| d.cell == amap::Cell::Bad || d.cell == amap::Cell::Pending)
                        .map_or(0, |d| d.start);
                    emit(Event::Log(format!(
                        "{} unreadable from LBA {}",
                        crate::human::plural(n, "sector", "sectors"),
                        crate::human::count(first)
                    )));
                }
                emit(Event::Map(
                    deltas
                        .into_iter()
                        .map(|d| (d.start..d.end, cell(d.cell)))
                        .collect(),
                ));
            }
            Update::Audio(_) => {}
        }
    }

    /// The page's result of a finished job.
    pub fn finished(&self, f: Finished) -> Result<Outcome, String> {
        let o = f.result?;
        let map = f.map.as_ref().map(convert_map);
        let extracted = Some(o.folder.join("files")).filter(|p| p.is_dir());
        Ok(Outcome {
            map_file: o.data_view.as_ref().map(|(_, m)| m.clone()),
            session_start: o.session_start,
            raw_first_lba: o.raw_first_lba,
            extracted,
            failed: o.failed,
            sectors: map.as_ref().map_or(0, |m| m.len()),
            clean: o.clean,
            verdict: o.verdict,
            folder: o.folder,
            image: o.data_view.map(|(image, _)| image),
            // The file holds the CLI's envelope; the page wants its report.
            report: f.report.map(|mut r| match r.get_mut("report") {
                Some(inner) if inner.is_object() => inner.take(),
                _ => r,
            }),
            map,
            seconds: self.started.elapsed().as_secs_f64(),
        })
    }
}

/// Run one command through appcore's drive worker on this thread.
fn through_worker(command: Command, stop: &Arc<AtomicBool>, sink: impl FnMut(Message)) {
    let (tx, rx) = mpsc::channel();
    // The receiver is alive: this cannot fail.
    let _ = tx.send(command);
    drop(tx);
    core::backup::worker(rx, sink, stop.clone());
}

/// The appcore job of a request.
pub fn job(req: &BackupRequest, settings: Option<&Path>) -> core::Job {
    let mut s = settings.map(core::Settings::load).unwrap_or_default();
    s.passes = req.passes;
    core::Job {
        project: req.project.clone(),
        label: req.label.clone(),
        device: req.device.clone(),
        extract: req.extract,
        read: req.read,
        settings: s,
    }
}

impl AppcoreBackend {
    fn allowed(&self, device: &Path) -> Result<(), String> {
        if self.drives().iter().any(|d| d.device == device) {
            Ok(())
        } else {
            Err(format!(
                "{} is not an allowed optical drive",
                device.display()
            ))
        }
    }
}

impl Backend for AppcoreBackend {
    fn drives(&self) -> Vec<DriveInfo> {
        sysfs::optical_drives(&self.sys, &self.filter)
    }

    fn probe(&self, device: &Path) -> Result<DiscInfo, String> {
        self.allowed(device)?;
        let mut d = optical::open_device(device, 3)?;
        let report = optical::probe::probe(&mut d)?;
        let label = if report.ready {
            core::udisks::label(device)
                .ok()
                .filter(|l| !l.is_empty())
                .or_else(|| sysfs::label(&self.sys, &self.udev, device))
                .unwrap_or_default()
        } else {
            String::new()
        };
        disc_info(device, &report, label)
    }

    fn run(&self, req: &BackupRequest, stop: &Arc<AtomicBool>, emit: &mut dyn FnMut(Event)) {
        if req.read {
            if let Err(e) = self.allowed(&req.device) {
                emit(Event::Finished(Err(e)));
                return;
            }
        }
        let mut feed = Feed::new(req.passes);
        let job = job(req, self.settings.as_deref());
        let mut result = None;
        // The page ejects after a clean read itself (Backend::eject), so
        // the worker's own automatic eject stays off.
        through_worker(Command::Run(Box::new(job), false), stop, |m| match m {
            Message::Update(u) => feed.update(u, emit),
            Message::Finished(f) => result = Some(feed.finished(*f)),
            Message::Drives(..) | Message::Ejected(_) => {}
        });
        emit(Event::Finished(result.unwrap_or_else(|| {
            Err("The drive worker ended without a result".into())
        })));
    }

    fn eject(&self, device: &Path) -> Result<String, String> {
        self.allowed(device)?;
        let mut result = Err("The drive worker ended without a result".to_owned());
        through_worker(
            Command::Eject(device.to_owned(), None),
            &Arc::new(AtomicBool::new(false)),
            |m| {
                if let Message::Ejected(r) = m {
                    result = r
                        .map(|_| "Disc ejected".to_owned())
                        .map_err(|e| format!("Eject failed: {e}"));
                }
            },
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree};
    use drivesalvage_vdrive::{in_process, DriveConfig, MediaKind, Medium, Replay, VirtualDrive};
    use std::fs;

    fn mini_iso(tag: &str) -> (PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("ds-gui-core-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("source/photos")).unwrap();
        for i in 0..8u8 {
            fs::write(tmp.join(format!("source/photos/p{i}.jpg")), vec![i; 60_000]).unwrap();
        }
        fs::write(tmp.join("source/readme.txt"), "demo").unwrap();
        let mut tree = Tree::from_dir(&tmp.join("source"), &ScanOptions::default())
            .unwrap()
            .tree;
        let time = Time::parse("2024-01-01T00:00:00Z").unwrap();
        tree.set_times(time);
        let image = tmp.join("disc.iso");
        plan(&tree, &Options::new(time))
            .unwrap()
            .write_iso(&image, false, &mut |_| {})
            .unwrap();
        (tmp, image)
    }

    #[test]
    fn maps_and_passes_translate() {
        let mut m = amap::SectorMap::new(0..100, 2048, "sector");
        m.set(0..50, amap::Cell::Good);
        m.set(60..70, amap::Cell::Gap);
        m.set(10..12, amap::Cell::Bad);
        let c = convert_map(&m);
        assert_eq!(c.range(), 0..100);
        assert_eq!(c.get(11), Some(Cell::Bad));
        assert_eq!(c.get(65), Some(Cell::Gap));
        assert_eq!(c.get(80), Some(Cell::Untried));

        let mut feed = Feed::new(3);
        let mut events = Vec::new();
        let p = |done, total| Update::Progress {
            done,
            total,
            failed: 0,
            speed: 1e6,
            eta: 1.0,
        };
        feed.update(Update::Step("Read disc".into()), &mut |e| events.push(e));
        feed.update(p(50, 100), &mut |e| events.push(e));
        feed.update(p(100, 100), &mut |e| events.push(e));
        feed.update(p(1, 4), &mut |e| events.push(e));
        let passes: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                Event::Progress(p) => Some(p.pass),
                _ => None,
            })
            .collect();
        assert_eq!(passes, [1, 1, 2]);
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Step(s) if s == "Read disc")));
    }

    /// A backup of a damaged virtual disc through appcore's job with the
    /// page's translation, then a re-export through appcore's drive worker
    /// (no drive opened), the path the app takes.
    #[test]
    fn a_backup_then_a_re_export_through_the_worker() {
        let (tmp, image) = mini_iso("job");
        let mut medium = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        medium
            .set_replay(Replay::from_bad_ranges(
                std::iter::once(40..44).collect(),
                "damage",
            ))
            .unwrap();
        let mut drive = in_process(VirtualDrive::with_medium(DriveConfig::default(), medium));
        let report = optical::probe::probe(&mut drive).unwrap();
        let disc = disc_info(Path::new("/dev/sr-test"), &report, "HOLIDAY_2024".into()).unwrap();
        assert_eq!(disc.kind, "dvd");
        assert!(disc.blocks > 44);

        let folder = core::make_job(&tmp, "HOLIDAY_2024").unwrap();
        let mut req = BackupRequest {
            project: folder.join("disc.dsr"),
            label: "HOLIDAY_2024".into(),
            device: "/dev/sr-test".into(),
            read: true,
            extract: true,
            passes: 2,
        };
        let mut feed = Feed::new(req.passes);
        let mut events = Vec::new();
        let outcome = job(&req, None)
            .run(
                Some((&mut drive, Some(65536))),
                &AtomicBool::new(false),
                &mut |u| feed.update(u, &mut |e| events.push(e)),
            )
            .unwrap();
        assert_eq!(outcome.failed, 4);
        assert!(!outcome.clean, "{}", outcome.verdict);
        assert!(events.iter().any(|e| matches!(e, Event::MapReset(_))));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Progress(p) if p.done == p.total)));
        assert!(events.iter().any(|e| matches!(e, Event::Map(_))));

        // Re-export through the worker: read off, nothing opened.
        req.read = false;
        let backend = AppcoreBackend {
            filter: Filter::default(),
            sys: tmp.join("no-sys"),
            udev: tmp.join("no-udev"),
            settings: None,
        };
        let mut events = Vec::new();
        backend.run(&req, &Arc::new(AtomicBool::new(false)), &mut |e| {
            events.push(e)
        });
        let Some(Event::Finished(Ok(o))) = events.pop() else {
            panic!("no result: {events:?}");
        };
        assert_eq!(o.failed, 4);
        assert!(o.verdict.contains("damaged"), "{}", o.verdict);
        let map = o.map.expect("final map");
        assert_eq!(map.counts()[Cell::Bad.index()], 4);
        let report = o.report.expect("file report");
        assert!(report["entries"].as_array().is_some_and(|e| !e.is_empty()));
        assert!(report["summary"]["damaged_files"].as_u64().unwrap_or(0) > 0);
        // A read on a drive outside the list is refused.
        req.read = true;
        let mut events = Vec::new();
        backend.run(&req, &Arc::new(AtomicBool::new(false)), &mut |e| {
            events.push(e)
        });
        assert!(matches!(&events[..], [Event::Finished(Err(e))] if e.contains("not an allowed")));
        assert!(backend.eject(Path::new("/dev/sr-test")).is_err());
        assert!(backend.probe(Path::new("/dev/sr-test")).is_err());
        let _ = fs::remove_dir_all(tmp);
    }
}
