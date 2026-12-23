// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests of the stall watchdog with the mock transport: a command that never
//! returns, one that returns late, one just past its timeout.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::mock::{MmcDevice, MmcReply, MockTransport};

/// Runs `f` on its own thread and fails the test when it has not finished
/// within `secs` (a hung watchdog must fail, not hang the test run).
fn deadline(secs: u64, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let h = thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(()) => h.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            // The body panicked: re-raise its panic.
            if let Err(p) = h.join() {
                std::panic::resume_unwind(p);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("test did not finish within {secs} s"),
    }
}

/// A gate a blocked command waits on until the test opens it.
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

/// READ (10) at LBA 666 blocks until the gate opens; at LBA 100 it takes
/// `slow`; LBA 7 panics; everything else answers at once.
struct Drive {
    gate: Gate,
    slow: Duration,
}

impl MmcDevice for Drive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        match cdb_lba(cdb) {
            Some(666) => self.gate.wait(),
            Some(100) => thread::sleep(self.slow),
            Some(7) => panic!("drive model panicked"),
            _ => {}
        }
        buf.fill(0xa5);
        MmcReply::Good {
            transferred: buf.len(),
        }
    }

    fn execute_out(&mut self, _cdb: &[u8], _data: &[u8]) -> MmcReply {
        MmcReply::Good { transferred: 0 }
    }
}

fn cfg(grace_ms: u64) -> StallConfig {
    StallConfig {
        grace: Duration::from_millis(grace_ms),
        poll: Duration::from_millis(5),
        repeat: Duration::from_millis(50),
        busy_wait: Duration::from_millis(50),
    }
}

type Notices = Arc<Mutex<Vec<StallNotice>>>;

fn watched(
    gate: &Gate,
    slow: Duration,
    timeout_ms: u64,
    grace_ms: u64,
    stop: &Arc<AtomicBool>,
) -> (Watched<MockTransport>, Notices) {
    let g = gate.clone();
    let notices: Notices = Arc::default();
    let n = Arc::clone(&notices);
    let s = Arc::clone(stop);
    let w = Watched::spawn(move || MockTransport::new().with_mmc(Drive { gate: g, slow }))
        .unwrap()
        .with_config(cfg(grace_ms))
        .with_timeout(Duration::from_millis(timeout_ms))
        .with_cancel(move || s.load(Ordering::SeqCst))
        .with_observer(move |e| n.lock().unwrap().push(e.clone()));
    (w, notices)
}

fn phases(n: &Notices) -> Vec<StallPhase> {
    n.lock().unwrap().iter().map(|e| e.phase).collect()
}

#[test]
fn commands_pass_through_with_their_data() {
    deadline(20, || {
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (mut w, n) = watched(&gate, Duration::ZERO, 1000, 1000, &stop);
        let mut b = vec![0u8; 2048 * 2];
        let r = w.mmc_in(&MmcCommand::read10(5, 2), &mut b).unwrap();
        assert_eq!(r.transferred, 4096);
        assert!(b.iter().all(|&x| x == 0xa5));
        // The allow-list still runs first, on the calling thread: an unknown
        // opcode never reaches the worker.
        assert!(w.stall_records().is_empty() && phases(&n).is_empty());
        let sent = w.with_inner(|t| t.sent().to_vec()).unwrap();
        assert_eq!(sent, ["READ (10)"]);
    });
}

#[test]
fn a_command_that_never_returns_is_reported_and_abandoned_on_stop() {
    deadline(20, || {
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (mut w, n) = watched(&gate, Duration::ZERO, 50, 100, &stop);
        // Ask to stop once the first stall report is in.
        let n2 = Arc::clone(&n);
        let s2 = Arc::clone(&stop);
        let stopper = thread::spawn(move || {
            let t0 = Instant::now();
            while n2.lock().unwrap().is_empty() && t0.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(5));
            }
            s2.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let mut b = vec![0u8; 2048];
        let e = w.mmc_in(&MmcCommand::read10(666, 1), &mut b).unwrap_err();
        let took = t0.elapsed();
        stopper.join().unwrap();
        assert!(
            matches!(
                e,
                TransportError::Stalled {
                    command: "READ (10)",
                    lba: Some(666),
                    sent: true,
                    ..
                }
            ),
            "{e}"
        );
        // Reported after timeout + grace (150 ms), well within a second.
        assert!(took >= Duration::from_millis(150), "{took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
        let ph = phases(&n);
        assert_eq!(ph.first(), Some(&StallPhase::Stalled));
        assert_eq!(ph.last(), Some(&StallPhase::Abandoned));
        let first = n.lock().unwrap()[0].clone();
        assert!(first.waited >= Duration::from_millis(150));
        assert!(first
            .message()
            .contains("drive not answering for 0 s (READ (10) at LBA 666"));
        assert!(e.to_string().contains("unplug and replug"));
        let rec = w.stall_records().to_vec();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].outcome, StallOutcome::Abandoned);
        assert_eq!(rec[0].lba, Some(666));
        assert!(w.pending());

        // The worker is still stuck: the next command is refused without I/O
        // after the short busy wait, so a restore cannot hang either.
        let t1 = Instant::now();
        let e = w
            .mmc_drive_state(
                drivesalvage_core::Policy::ReadOnlyWithDriveState,
                &MmcCommand::set_cd_speed(0xffff),
                &[],
            )
            .unwrap_err();
        assert!(
            matches!(e, TransportError::Stalled { sent: false, .. }),
            "{e}"
        );
        assert!(t1.elapsed() < Duration::from_secs(2));

        // The drive comes back: the worker finishes the old command and the
        // transport works again.
        gate.open();
        stop.store(false, Ordering::SeqCst);
        let mut b = vec![0u8; 2048];
        w.mmc_in(&MmcCommand::read10(5, 1), &mut b).unwrap();
        assert!(!w.pending());
        let sent = w.with_inner(|t| t.sent().to_vec()).unwrap();
        assert_eq!(sent, ["READ (10)", "READ (10)"]);
    });
}

#[test]
fn a_stall_that_ends_is_reported_as_answered() {
    deadline(20, || {
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        // Timeout 20 ms + grace 30 ms; the command takes 300 ms.
        let (mut w, n) = watched(&gate, Duration::from_millis(300), 20, 30, &stop);
        let mut b = vec![0u8; 2048];
        w.mmc_in(&MmcCommand::read10(100, 1), &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 0xa5));
        let ph = phases(&n);
        assert_eq!(ph.first(), Some(&StallPhase::Stalled));
        assert_eq!(ph.last(), Some(&StallPhase::Answered));
        // Repeated while it lasted (every 50 ms).
        assert!(ph.iter().filter(|p| **p == StallPhase::Stalled).count() >= 2);
        let rec = w.stall_records();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].outcome, StallOutcome::Answered);
        assert!(rec[0].waited_ms >= 300);
    });
}

#[test]
fn a_command_just_past_its_timeout_is_no_stall() {
    deadline(20, || {
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        // Timeout 100 ms, the command takes 150 ms, the grace is 1 s.
        let (mut w, n) = watched(&gate, Duration::from_millis(150), 100, 1000, &stop);
        let mut b = vec![0u8; 2048];
        w.mmc_in(&MmcCommand::read10(100, 1), &mut b).unwrap();
        assert!(phases(&n).is_empty());
        assert!(w.stall_records().is_empty());
    });
}

#[test]
fn a_slow_command_within_its_timeout_is_not_abandoned_on_stop() {
    deadline(20, || {
        let gate = Gate::default();
        // Stop is requested from the start, but the command is within its
        // 1 s timeout: it finishes normally.
        let stop = Arc::new(AtomicBool::new(true));
        let (mut w, n) = watched(&gate, Duration::from_millis(100), 1000, 1000, &stop);
        let mut b = vec![0u8; 2048];
        w.mmc_in(&MmcCommand::read10(100, 1), &mut b).unwrap();
        assert!(phases(&n).is_empty());
    });
}

#[test]
fn a_panic_in_the_transport_reaches_the_caller() {
    deadline(20, || {
        let gate = Gate::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (mut w, _) = watched(&gate, Duration::ZERO, 1000, 1000, &stop);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut b = vec![0u8; 2048];
            let _ = w.mmc_in(&MmcCommand::read10(7, 1), &mut b);
        }));
        assert!(r.is_err());
        // The worker survives a panicking command.
        let mut b = vec![0u8; 2048];
        w.mmc_in(&MmcCommand::read10(5, 1), &mut b).unwrap();
    });
}

#[test]
fn lba_of_read_commands() {
    assert_eq!(
        cdb_lba(MmcCommand::read10(0x0102_0304, 1).cdb()),
        Some(0x0102_0304)
    );
    assert_eq!(cdb_lba(MmcCommand::read12(9, 1).cdb()), Some(9));
    assert_eq!(
        cdb_lba(crate::scsi::read16(0x1_0000_0000, 1).cdb()),
        Some(0x1_0000_0000)
    );
    assert_eq!(cdb_lba(MmcCommand::test_unit_ready().cdb()), None);
    assert_eq!(cdb_lba(&[]), None);
    assert_eq!(cdb_lba(&[0x28, 0]), None);
}

#[test]
fn grace_parsing() {
    assert_eq!(parse_grace("60"), Ok(60));
    assert_eq!(parse_grace(" 5 "), Ok(5));
    assert!(parse_grace("0").is_err());
    assert!(parse_grace("86401").is_err());
    assert!(parse_grace("x").is_err());
}
