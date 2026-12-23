// SPDX-License-Identifier: GPL-3.0-or-later
//! `optical read` against a virtual drive that stops answering: the read is
//! stopped while a command never returns, saves what it read, reports the
//! stall (also in a project's case log) and says that the drive settings were
//! not restored; a command that is only slow is no stall.
//!
//! Every test runs under a deadline: a watchdog that hangs fails the test
//! instead of hanging the test run.
//!
//! Provenance: our own tests; the drive is the in-process virtual drive and
//! all data is generated.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_transport::watchdog::{StallConfig, StallPhase};
use drivesalvage_transport::{StallNotice, Watched};
use drivesalvage_vdrive::{DriveConfig, MediaKind, Medium, SharedDrive, VirtualDrive};
use serde_json::Value;

use crate::optical::{parse, read_with, OpticalCmd, ReadArgs};
use crate::testutil::TempDir;

fn deadline(secs: u64, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let h = thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(()) => h.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(p) = h.join() {
                std::panic::resume_unwind(p);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("test did not finish within {secs} s"),
    }
}

#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn open(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }

    fn wait(&self) {
        let g = self.0 .0.lock().unwrap();
        let _g = self.0 .1.wait_while(g, |open| !*open).unwrap();
    }
}

/// The virtual drive, except that a READ (10)/(12) covering `at` waits for
/// the gate (`slow` zero) or takes `slow`.
struct Hang {
    drive: SharedDrive,
    gate: Gate,
    at: i64,
    slow: Duration,
}

fn read_extent(cdb: &[u8]) -> Option<(i64, i64)> {
    let be = |b: &[u8]| b.iter().fold(0i64, |a, &x| (a << 8) | i64::from(x));
    match cdb.first()? {
        0x28 => Some((be(&cdb[2..6]), be(&cdb[7..9]))),
        0xa8 => Some((be(&cdb[2..6]), be(&cdb[6..10]))),
        _ => None,
    }
}

impl MmcDevice for Hang {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        if let Some((lba, n)) = read_extent(cdb) {
            if (lba..lba + n).contains(&self.at) {
                if self.slow.is_zero() {
                    self.gate.wait();
                } else {
                    thread::sleep(self.slow);
                }
            }
        }
        self.drive.execute(cdb, buf)
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.drive.execute_out(cdb, data)
    }
}

/// A 64-block ISO image.
fn iso(dir: &TempDir) -> PathBuf {
    let p = dir.join("disc.iso");
    let data: Vec<u8> = (0..64 * 2048u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&p, data).unwrap();
    p
}

fn read_args(words: &[&str]) -> ReadArgs {
    let mut v = vec!["read".to_string(), "/dev/sr0".to_string()];
    v.extend(words.iter().map(|w| w.to_string()));
    v.push("--json".into());
    match parse(&v) {
        Ok(Some(OpticalCmd::Read(a))) => a,
        other => panic!("{other:?}"),
    }
}

/// The virtual drive with `image` on a watched transport: timeout 50 ms,
/// grace `grace_ms`. The stop flag is raised at the first stall report.
fn watched(
    image: &Path,
    gate: &Gate,
    at: i64,
    slow: Duration,
    grace_ms: u64,
    stop: &Arc<AtomicBool>,
) -> (Watched<MockTransport>, Arc<Mutex<Vec<StallNotice>>>) {
    let image = image.to_path_buf();
    let g = gate.clone();
    let notices: Arc<Mutex<Vec<StallNotice>>> = Arc::default();
    let n = Arc::clone(&notices);
    let s1 = Arc::clone(stop);
    let s2 = Arc::clone(stop);
    let w = Watched::spawn(move || {
        let m = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        let drive = SharedDrive::new(VirtualDrive::with_medium(DriveConfig::default(), m));
        MockTransport::new().with_mmc(Hang {
            drive,
            gate: g,
            at,
            slow,
        })
    })
    .unwrap()
    .with_config(StallConfig {
        grace: Duration::from_millis(grace_ms),
        poll: Duration::from_millis(5),
        repeat: Duration::from_millis(100),
        busy_wait: Duration::from_millis(50),
    })
    .with_timeout(Duration::from_millis(50))
    .with_cancel(move || s1.load(Ordering::SeqCst))
    .with_observer(move |e| {
        if e.phase == StallPhase::Stalled {
            s2.store(true, Ordering::SeqCst);
        }
        n.lock().unwrap().push(e.clone());
    });
    (w, notices)
}

#[test]
fn a_drive_that_stops_answering_is_reported_and_the_project_saved() {
    deadline(60, || {
        let dir = TempDir::new("stall-project");
        let image = iso(&dir);
        let proj = dir.join("disc.dsr");
        let p = proj.to_str().unwrap();
        let a = read_args(&["--project", p, "--passes", "1"]);
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (mut w, notices) = watched(&image, &gate, 40, Duration::ZERO, 100, &stop);
        let st = Arc::clone(&stop);
        let d = read_with(
            &mut w,
            &a,
            Some(65_536),
            &move || st.load(Ordering::SeqCst),
            &mut |_| {},
        );
        let d = crate::stall::finish(d, &w);
        assert_eq!(d.code, crate::stall::EXIT_STALLED, "{}\n{}", d.out, d.err);
        assert!(d.err.contains("Unplug and replug"), "{}", d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        let r = &v["result"];
        assert!(
            r["stopped"]
                .as_str()
                .unwrap()
                .contains("drive not answering"),
            "{r}"
        );
        // What was read before the hang is in the project.
        assert_eq!(r["recovered"], 32, "{r}");
        let stalls = r["stalls"].as_array().unwrap();
        assert_eq!(stalls.len(), 1, "{r}");
        assert_eq!(stalls[0]["outcome"], "abandoned");
        assert_eq!(stalls[0]["lba"], 32);
        let ph: Vec<StallPhase> = notices.lock().unwrap().iter().map(|n| n.phase).collect();
        assert_eq!(ph.first(), Some(&StallPhase::Stalled));
        assert_eq!(ph.last(), Some(&StallPhase::Abandoned));
        // The case log keeps the stall for a later run.
        let log = std::fs::read_to_string(proj.join("events.jsonl")).unwrap();
        let stall = log
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|e| e["event"] == "drive-stall")
            .unwrap_or_else(|| panic!("no drive-stall event in\n{log}"));
        assert_eq!(stall["data"]["lba"], 32);
        // The drive comes back: the worker ends.
        gate.open();
        drop(w);

        // The next run on the project names the place and resumes.
        let stop = Arc::new(AtomicBool::new(false));
        let (mut w, notices) = watched(&image, &gate, -1, Duration::ZERO, 100, &stop);
        let d = read_with(&mut w, &a, Some(65_536), &|| false, &mut |_| {});
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        let warned = v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("stopped answering at LBA 32"));
        assert!(warned, "{}", v["warnings"]);
        assert_eq!(v["result"]["recovered"], 64);
        assert!(notices.lock().unwrap().is_empty());
    });
}

#[test]
fn drive_settings_are_reported_as_not_restored_when_the_drive_hangs() {
    deadline(60, || {
        let dir = TempDir::new("stall-state");
        let image = iso(&dir);
        let store = dir.join("s.dsm");
        let mut a = read_args(&[
            "--store",
            store.to_str().unwrap(),
            "--passes",
            "1",
            "--allow-drive-state",
            "--read-speed",
            "4x",
        ]);
        a.json = false;
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (mut w, _) = watched(&image, &gate, 40, Duration::ZERO, 100, &stop);
        let st = Arc::clone(&stop);
        let d = read_with(
            &mut w,
            &a,
            Some(65_536),
            &move || st.load(Ordering::SeqCst),
            &mut |_| {},
        );
        assert_eq!(d.code, crate::stall::EXIT_STALLED, "{}\n{}", d.out, d.err);
        // Human report: the stall and the failed restore.
        assert!(d.out.contains("Drive stall"), "{}", d.out);
        assert!(d.out.contains("no answer after"), "{}", d.out);
        assert!(d.out.contains("RESTORE FAILED"), "{}", d.out);
        assert!(d.err.contains("NOT restored"), "{}", d.err);
        assert!(
            d.err.contains("an earlier command is still out"),
            "{}",
            d.err
        );
        // Once the drive answers again, the old command finishes and a
        // restore by hand goes through.
        gate.open();
        stop.store(false, Ordering::SeqCst);
        let sent = w.with_inner(|t| t.data_out().len()).unwrap();
        assert!(sent >= 1, "the speed change went out");
    });
}

#[test]
fn a_slow_command_is_no_stall() {
    deadline(60, || {
        let dir = TempDir::new("stall-slow");
        let image = iso(&dir);
        let store = dir.join("s.dsm");
        let a = read_args(&["--store", store.to_str().unwrap(), "--passes", "1"]);
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        // 120 ms for the chunk with LBA 40: past the 50 ms timeout, within
        // the 1 s grace.
        let (mut w, notices) = watched(&image, &gate, 40, Duration::from_millis(120), 1000, &stop);
        let st = Arc::clone(&stop);
        let d = read_with(
            &mut w,
            &a,
            Some(65_536),
            &move || st.load(Ordering::SeqCst),
            &mut |_| {},
        );
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["recovered"], 64);
        assert!(v["result"].get("stalls").is_none());
        assert!(notices.lock().unwrap().is_empty());
    });
}
