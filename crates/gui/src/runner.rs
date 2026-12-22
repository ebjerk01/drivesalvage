// SPDX-License-Identifier: GPL-3.0-or-later
//! The job runner bridge: one worker thread per page runs the backend's
//! drive commands in order (a probe never races a backup on the same
//! drive), with a shared stop flag for cancel. Its messages go to a channel;
//! `notify` tells the UI thread to drain it (in the app through
//! `slint::invoke_from_event_loop`, in tests directly).
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use crate::backend::{Backend, BackupRequest, DiscInfo, DriveInfo, Event};

/// What the worker does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// List the drives and probe the given (or first) one.
    Probe(Option<PathBuf>),
    Run(BackupRequest),
    Eject(PathBuf),
}

/// What the worker reports.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Drives(Vec<DriveInfo>, Option<(PathBuf, Result<DiscInfo, String>)>),
    Job(Event),
    Ejected(PathBuf, Result<String, String>),
}

pub struct Worker {
    tx: Sender<Command>,
    pub stop: Arc<AtomicBool>,
    /// A probe is queued or running (the periodic check skips a turn).
    pub probing: Arc<AtomicBool>,
}

impl Worker {
    /// Start the worker thread. `notify` runs on the worker after each
    /// message is queued in the returned receiver.
    pub fn spawn(
        backend: Arc<dyn Backend>,
        notify: impl Fn() + Send + 'static,
    ) -> (Worker, Receiver<Msg>) {
        let (tx, rx) = mpsc::channel::<Command>();
        let (out, incoming) = mpsc::channel::<Msg>();
        let stop = Arc::new(AtomicBool::new(false));
        let probing = Arc::new(AtomicBool::new(false));
        let (flag, busy) = (stop.clone(), probing.clone());
        std::thread::Builder::new()
            .name("disc backup".into())
            .spawn(move || {
                let send = |m: Msg| {
                    let ok = out.send(m).is_ok();
                    notify();
                    ok
                };
                while let Ok(cmd) = rx.recv() {
                    let alive = match cmd {
                        Command::Probe(want) => {
                            let list = backend.drives();
                            let device = want
                                .filter(|w| list.iter().any(|d| &d.device == w))
                                .or_else(|| list.first().map(|d| d.device.clone()));
                            let disc = device.map(|d| {
                                let r =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        backend.probe(&d)
                                    }))
                                    .unwrap_or_else(|_| Err("Internal error while probing".into()));
                                (d, r)
                            });
                            busy.store(false, Ordering::Relaxed);
                            send(Msg::Drives(list, disc))
                        }
                        Command::Run(req) => {
                            flag.store(false, Ordering::Relaxed);
                            let mut finished = false;
                            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                backend.run(&req, &flag, &mut |e| {
                                    finished |= matches!(e, Event::Finished(_));
                                    send(Msg::Job(e));
                                });
                            }));
                            if r.is_err() || !finished {
                                send(Msg::Job(Event::Finished(Err(
                                    "Internal error; see the work log".into(),
                                ))))
                            } else {
                                true
                            }
                        }
                        Command::Eject(d) => {
                            let r = backend.eject(&d);
                            send(Msg::Ejected(d, r))
                        }
                    };
                    if !alive {
                        break;
                    }
                }
            })
            .expect("start the worker thread");
        (Worker { tx, stop, probing }, incoming)
    }

    pub fn send(&self, c: Command) {
        if matches!(c, Command::Probe(_)) {
            self.probing.store(true, Ordering::Relaxed);
        }
        let _ = self.tx.send(c);
    }

    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::demo::DemoBackend;
    use std::time::Duration;

    #[test]
    fn commands_run_in_order_and_cancel_stops_a_job() {
        let backend = Arc::new(DemoBackend {
            delay: Duration::from_millis(2),
            chunk: 2_000,
        });
        let (w, rx) = Worker::spawn(backend, || {});
        w.send(Command::Probe(None));
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Msg::Drives(list, Some((dev, Ok(disc)))) => {
                assert_eq!(list.len(), 2);
                assert_eq!(dev, PathBuf::from("/dev/sr1"));
                assert_eq!(disc.label, "HOLIDAY_2024");
            }
            m => panic!("{m:?}"),
        }
        w.send(Command::Run(BackupRequest {
            project: "/demo/j/disc.dsr".into(),
            label: "x".into(),
            device: "/dev/sr1".into(),
            read: true,
            extract: false,
            passes: 2,
        }));
        w.send(Command::Eject("/dev/sr1".into()));
        // Let it start, then cancel.
        let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(first, Msg::Job(Event::MapReset(_))));
        w.cancel();
        let mut ended = None;
        while let Ok(m) = rx.recv_timeout(Duration::from_secs(20)) {
            match m {
                Msg::Job(Event::Finished(r)) => ended = Some(r),
                Msg::Ejected(_, r) => {
                    assert!(ended.is_some(), "the eject waits for the job");
                    assert!(r.is_ok());
                    break;
                }
                _ => {}
            }
        }
        assert!(ended.unwrap().unwrap_err().contains("Cancelled"));
    }
}
