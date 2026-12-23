// SPDX-License-Identifier: GPL-3.0-or-later
//! The drive worker of the Disc backup page: one thread that owns every
//! drive command of the page (probe the selected drive, run a backup or a
//! re-export, eject), one at a time, so background drive checks never race a
//! backup. The page sends [`Command`]s over a channel and gets [`Message`]s
//! back through a sink of its choice (the GTK page forwards them into the
//! main loop); see [`spawn`].
//!
//! Provenance: original code over the CLI library (optical probe and open),
//! the app's backup job ([`crate::Job`]) and UDisks2 ([`crate::udisks`]);
//! split out of the GTK page.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use drivesalvage::optical::{self, DriveReport};
use serde_json::{json, Value};

use crate::sectormap::{Cell, SectorMap};
use crate::{udisks, Job, Outcome, Update};

/// The disc in the selected drive.
#[derive(Debug)]
pub struct Disc {
    pub device: PathBuf,
    /// Volume label from udisks (empty when unknown or no disc).
    pub label: String,
    pub report: DriveReport,
}

/// What a backup hands back, with the files it read for the result view.
#[derive(Debug)]
pub struct Finished {
    pub project: PathBuf,
    pub result: Result<Outcome, String>,
    /// The final sector map (with the gaps between sessions marked).
    pub map: Option<SectorMap>,
    /// The file report (`disc files --json`) of the export.
    pub report: Option<Value>,
}

/// From the worker to the page.
#[derive(Debug)]
pub enum Message {
    /// Drive list and the selected drive's disc (or why there is none).
    Drives(Vec<PathBuf>, Result<Box<Disc>, String>),
    Update(Update),
    Finished(Box<Finished>),
    /// An explicit eject: how the tray was opened, or why it was not.
    Ejected(Result<&'static str, String>),
}

/// From the page to the worker.
pub enum Command {
    /// List the optical drives and probe the given one (or the first).
    Probe(Option<PathBuf>),
    /// Run a backup (or, with `read` off, a re-export of the project);
    /// the flag asks for an eject after a clean read.
    Run(Box<Job>, bool),
    /// Eject the disc of a drive, logged into the project's job folder.
    Eject(PathBuf, Option<PathBuf>),
}

/// One line about the disc: label, medium, size and session state.
pub fn describe(device: &Path, report: &DriveReport, label: &str) -> String {
    match crate::medium(report) {
        Ok(kind) => format!(
            "{} · {} · {} · {}",
            if label.is_empty() {
                "Unnamed disc"
            } else {
                label
            },
            kind.to_uppercase(),
            crate::human::bytes(report.blocks().unwrap_or(0) * 2048),
            report
                .disc
                .as_ref()
                .map(|d| format!(
                    "{}, {} session(s)",
                    drivesalvage_core::mmc::disc_status_name(d.disc_status),
                    d.sessions
                ))
                .unwrap_or_else(|| "session information unavailable".into())
        ),
        Err(e) => format!("{e} ({})", device.display()),
    }
}

/// Start the worker thread. Returns where to send commands and the flag
/// that cancels a running backup. The worker ends when the sender is
/// dropped. `sink` runs on the worker thread.
pub fn spawn(
    sink: impl FnMut(Message) + Send + 'static,
) -> (mpsc::Sender<Command>, Arc<AtomicBool>) {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    std::thread::Builder::new()
        .name("disc backup".into())
        .spawn(move || worker(rx, sink, flag))
        .expect("spawn the drive worker");
    (tx, stop)
}

/// The worker loop: runs every command in order until `rx` closes.
pub fn worker(rx: mpsc::Receiver<Command>, mut sink: impl FnMut(Message), stop: Arc<AtomicBool>) {
    while let Ok(command) = rx.recv() {
        match command {
            Command::Probe(selected) => {
                let list = crate::disks::optical_drives();
                // Only with no drive asked for does the first one stand in. A
                // drive that was asked for but is gone is an error: probing
                // another drive instead could touch one the caller filtered
                // out (a test filter, or a drive busy elsewhere).
                let selected = match selected {
                    None => list.first().cloned().ok_or("No optical drive found"),
                    Some(p) if list.contains(&p) => Ok(p),
                    Some(_) => Err("The chosen drive is no longer there"),
                };
                let disc = match selected {
                    Ok(device) => optical::open_device(&device, 3)
                        .and_then(|mut d| optical::probe::probe(&mut d))
                        .map(|report| {
                            let label = if report.ready {
                                udisks::label(&device).unwrap_or_default()
                            } else {
                                String::new()
                            };
                            Box::new(Disc {
                                device,
                                label,
                                report,
                            })
                        }),
                    Err(e) => Err(e.into()),
                };
                sink(Message::Drives(list, disc));
            }
            Command::Run(job, auto_eject) => {
                let finished = run(&job, auto_eject, &stop, &mut |u| sink(Message::Update(u)));
                sink(Message::Finished(Box::new(finished)));
            }
            Command::Eject(device, project) => {
                let result = udisks::eject(&device).map_err(|e| e.to_string());
                let _ = crate::log(
                    project.as_deref().and_then(Path::parent),
                    "eject",
                    json!({"device":device,"result":result}),
                );
                sink(Message::Ejected(result));
            }
        }
    }
}

/// One backup (or re-export) with the automatic eject, and the files the
/// result view shows, read here and not on the UI thread.
fn run(
    job: &Job,
    auto_eject: bool,
    stop: &Arc<AtomicBool>,
    update: &mut dyn FnMut(Update),
) -> Finished {
    let project = job.project.clone();
    let mut result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if job.read {
            let d = optical::open_device(&job.device, 30)?;
            let max = d.max_transfer_bytes();
            // Commands run on an I/O thread with a stall watchdog: a drive
            // that stops answering shows in the app's status (stall::current)
            // and Cancel ends the wait (drivesalvage::stall).
            let flag = Arc::clone(stop);
            let d = drivesalvage::stall::watch(
                d,
                std::time::Duration::from_secs(30),
                None,
                move || flag.load(Ordering::SeqCst),
                drivesalvage::stall::Sink::Quiet,
            )?;
            // Drive settings without root: through drivesalvage-helper
            // (polkit asks once); the reads stay in this process, behind the
            // watchdog.
            let wants = job
                .settings
                .read_args()
                .iter()
                .any(|a| a == "--allow-drive-state");
            let mut d =
                drivesalvage_transport::helper::HelperTransport::auto(d, &job.device, wants)?;
            job.run(Some((&mut d, max)), stop, update)
        } else {
            job.run::<drivesalvage_transport::linux::LinuxDevice>(None, stop, update)
        }
    }))
    .unwrap_or_else(|_| Err(crate::task::PANICKED.into()));
    if auto_eject
        && job.read
        && result.as_ref().is_ok_and(|r| r.clean)
        && !stop.load(Ordering::Relaxed)
    {
        let e = udisks::eject(&job.device).map_err(|e| e.to_string());
        let _ = crate::log(
            project.parent(),
            "eject",
            json!({"automatic":true,"result":e}),
        );
        if let (Err(e), Ok(outcome)) = (e, &mut result) {
            outcome.verdict.push_str(&format!(" · Eject failed: {e}"));
        }
    }
    let (map, report) = match &result {
        Ok(o) => (
            o.map
                .as_ref()
                .and_then(|(m, s)| crate::rescue::load_map(m, *s))
                .map(|mut m| {
                    for g in &o.between_sessions {
                        m.set(g.clone(), Cell::Gap);
                    }
                    m
                }),
            o.file_report
                .as_ref()
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| serde_json::from_slice(&b).ok()),
        ),
        Err(_) => (None, None),
    };
    Finished {
        project,
        result,
        map,
        report,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{make_job, Settings};
    use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree};
    use drivesalvage_vdrive::{in_process, DriveConfig, MediaKind, Medium, Replay, VirtualDrive};
    use std::fs;
    use std::time::Duration;

    /// A re-export through the worker: no drive is opened (`read` off), the
    /// updates and then one Finished arrive in order, with the map and the
    /// file report of the project read for the result view.
    #[test]
    fn the_worker_re_exports_a_project_without_a_drive() {
        let tmp = std::env::temp_dir().join(format!("ds-appcore-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("source")).unwrap();
        fs::write(tmp.join("source/a.txt"), "contents").unwrap();
        let mut tree = Tree::from_dir(&tmp.join("source"), &ScanOptions::default())
            .unwrap()
            .tree;
        let time = Time::parse("2024-01-01T00:00:00Z").unwrap();
        tree.set_times(time);
        let image = tmp.join("original.iso");
        plan(&tree, &Options::new(time))
            .unwrap()
            .write_iso(&image, false, &mut |_| {})
            .unwrap();
        let mut medium = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        medium
            .set_replay(Replay::from_bad_ranges(
                std::iter::once(0..1).collect(),
                "damage",
            ))
            .unwrap();
        let mut drive = in_process(VirtualDrive::with_medium(DriveConfig::default(), medium));
        let folder = make_job(&tmp, "Worker").unwrap();
        let mut job = Job {
            project: folder.join("disc.dsr"),
            label: "Worker".into(),
            // Never opened: the re-export below reads no drive.
            device: tmp.join("no-such-drive"),
            extract: false,
            read: true,
            settings: Settings::default(),
        };
        let first = job
            .run(
                Some((&mut drive, Some(65536))),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(first.failed, 1);

        job.read = false;
        let (out, msgs) = mpsc::channel();
        let (tx, _stop) = spawn(move |m| {
            let _ = out.send(m);
        });
        tx.send(Command::Run(Box::new(job), true)).unwrap();
        let mut steps = 0;
        let finished = loop {
            match msgs.recv_timeout(Duration::from_secs(60)).expect("message") {
                Message::Update(_) => steps += 1,
                Message::Finished(f) => break f,
                m => panic!("unexpected {m:?}"),
            }
        };
        assert!(steps > 0);
        let outcome = finished.result.as_ref().expect("re-export");
        assert_eq!(outcome.failed, 1);
        let map = finished.map.expect("sector map");
        assert!(map.count(Cell::Bad) + map.count(Cell::Pending) > 0);
        assert!(finished.report.is_some());
        // Dropping the sender ends the worker, which drops the sink.
        drop(tx);
        assert!(msgs.recv_timeout(Duration::from_secs(10)).is_err());
        fs::remove_dir_all(tmp).unwrap();
    }
}
