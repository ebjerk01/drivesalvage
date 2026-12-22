// SPDX-License-Identifier: GPL-3.0-or-later
//! Alerts from an archive batch (`--alert`, docs/ALERTS.md): the batch's
//! events become [`Alert`]s, sent on a thread of their own so a slow mail
//! server never holds up the drives.
//!
//! [`AlertWatch`] decides (no I/O, testable): a disc archived, archived with
//! errors or failed, a protected disc refused, a drive that needs attention,
//! every drive idle, the loader needing a person, the batch completed, and
//! the library's disk running low (checked between discs). [`Alerter`] sends
//! them with the user's settings through `drivesalvage_notify::send`.
//!
//! Provenance: original code over the `drivesalvage-notify` crate.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use drivesalvage_archive::batch::BatchReport;
use drivesalvage_archive::model::State;
use drivesalvage_notify::{Alert, Event, Outcome};

use super::engine::BatchEvent;

/// Decides which batch events become alerts.
#[derive(Debug, Clone)]
pub struct AlertWatch {
    library: PathBuf,
    drives: Vec<PathBuf>,
    /// Per drive: waiting for a disc (true) or busy / ended.
    waiting: Vec<bool>,
    ended: Vec<bool>,
    /// A disc was handled (no "idle" alert at the start of a batch).
    worked: bool,
    /// The "storage low" alert was sent (again only after it recovered).
    storage_low: bool,
    /// Alert below this many GB free.
    pub min_gb: u64,
}

impl AlertWatch {
    pub fn new(library: &Path, drives: &[PathBuf], min_gb: u64) -> AlertWatch {
        AlertWatch {
            library: library.to_owned(),
            drives: drives.to_vec(),
            waiting: vec![false; drives.len()],
            ended: vec![false; drives.len()],
            worked: false,
            storage_low: false,
            min_gb,
        }
    }

    fn drive(&self, i: Option<usize>) -> Option<String> {
        i.and_then(|i| self.drives.get(i))
            .map(|p| p.display().to_string())
    }

    fn lib(&self) -> String {
        self.library.display().to_string()
    }

    /// The alerts one event raises.
    pub fn event(&mut self, drive: Option<usize>, e: &BatchEvent) -> Vec<Alert> {
        let on = |a: Alert, d: Option<String>| match d {
            Some(d) => a.drive(d),
            None => a,
        };
        let dname = self.drive(drive);
        let mut out = Vec::new();
        if let Some(i) = drive.filter(|i| *i < self.waiting.len()) {
            match e {
                BatchEvent::Waiting { .. } => self.waiting[i] = true,
                BatchEvent::DriveDone { .. } => {
                    self.waiting[i] = false;
                    self.ended[i] = true;
                }
                BatchEvent::Read { .. } => {}
                _ => self.waiting[i] = false,
            }
        }
        match e {
            BatchEvent::Done {
                id,
                label,
                folder,
                state,
                verdict,
                ..
            } => {
                self.worked = true;
                let a = if *state == State::Complete {
                    Alert::new(
                        Event::DiscArchived,
                        format!("Disc archived: {label}"),
                        format!("{verdict}. Kept in {}.", folder.display()),
                    )
                } else {
                    Alert::new(
                        Event::DiscArchivedWithErrors,
                        format!("Disc archived with errors: {label}"),
                        format!(
                            "{}: {verdict}. It is on the \"needs another pass\" list; \
                             try it again later, in another drive if you have one.",
                            state.describe()
                        ),
                    )
                };
                out.push(on(a.disc(id.clone()).library(self.lib()), dname));
            }
            BatchEvent::Refused { label, id, reason } => {
                self.worked = true;
                let a = Alert::new(
                    Event::ProtectedRefused,
                    format!("Copy-protected disc set aside: {label}"),
                    format!("{reason}. Take it out of the batch; nothing was decrypted."),
                );
                out.push(on(a.disc(id.clone()).library(self.lib()), dname));
            }
            BatchEvent::Failed { label, error } => {
                self.worked = true;
                let a = Alert::new(
                    Event::DiscAttention,
                    format!("Disc could not be archived: {label}"),
                    format!("{error}. Look at the disc (clean it, or try another drive)."),
                );
                out.push(on(a.library(self.lib()), dname));
            }
            BatchEvent::Skipped { .. } => self.worked = true,
            BatchEvent::Attention { reason } => {
                let a = Alert::new(
                    Event::DiscAttention,
                    format!(
                        "Drive needs attention: {}",
                        dname.clone().unwrap_or_else(|| "a drive".into())
                    ),
                    format!("{reason}. The other drives go on."),
                );
                out.push(on(a.library(self.lib()), dname));
            }
            BatchEvent::Loader {
                op,
                error,
                needs_person,
                ..
            } if *needs_person => {
                let a = Alert::new(
                    Event::LoaderProblem,
                    "The disc loader needs you",
                    format!("{error} (while it did: {op}). Fix it at the robot, then start the batch again."),
                );
                out.push(on(a.library(self.lib()), dname));
            }
            _ => {}
        }
        out
    }

    /// Every drive still in the batch waits for a disc, after at least one
    /// disc (the start of a batch is not "idle"). [`Alerter`] raises the
    /// "drives idle" alert when this stays true for a while.
    pub fn idle(&self) -> bool {
        let live: Vec<usize> = (0..self.waiting.len())
            .filter(|i| !self.ended[*i])
            .collect();
        self.worked && !live.is_empty() && live.iter().all(|i| self.waiting[*i])
    }

    /// The "drives idle" alert.
    pub fn idle_alert(&self) -> Alert {
        Alert::new(
            Event::DrivesIdle,
            if self.drives.len() == 1 {
                "The drive is waiting for a disc".to_owned()
            } else {
                "Every drive is waiting for a disc".to_owned()
            },
            "Insert the next discs, or stop the batch.",
        )
        .library(self.lib())
    }

    /// The "storage low" alert after a disc, from the bytes free where the
    /// library is (`None`: unknown).
    pub fn after_disc(&mut self, free: Option<u64>) -> Option<Alert> {
        let free = free?;
        match drivesalvage_notify::storage::alert_for(&self.library, free, self.min_gb) {
            Some(a) if !self.storage_low => {
                self.storage_low = true;
                Some(a)
            }
            Some(_) => None,
            None => {
                self.storage_low = false;
                None
            }
        }
    }

    /// The "batch completed" alert.
    pub fn batch_ended(&self, r: &BatchReport, report: &Path) -> Alert {
        let attention = r.drives.iter().filter(|d| d.attention.is_some()).count();
        let mut msg = format!(
            "{}: {}.",
            r.reason.as_deref().unwrap_or("ended"),
            r.counts_line()
        );
        if !r.needs_another_pass.is_empty() {
            msg.push_str(&format!(
                " {} disc(s) need another pass.",
                r.needs_another_pass.len()
            ));
        }
        if attention > 0 {
            msg.push_str(&format!(" {attention} drive(s) need attention."));
        }
        msg.push_str(&format!(
            " Report: {}",
            report.with_extension("html").display()
        ));
        Alert::new(
            Event::BatchCompleted,
            format!("Batch finished: {}", r.title()),
            msg,
        )
        .library(self.lib())
    }
}

/// What the alert thread gets.
enum ToSend {
    Alert(Alert),
    /// The drives became idle (`Some`: the alert to send if they stay idle
    /// until the time limit) or busy again (`None`).
    Idle(Option<Alert>),
}

/// What was sent: each alert with what every sink did.
pub type Sent = Vec<(Alert, Vec<Outcome>)>;

/// Default time every drive must wait before the "drives idle" alert.
pub const IDLE_ALERT: Duration = Duration::from_secs(120);

/// Sends alerts on a thread of its own with the settings in `dir`.
pub struct Alerter {
    pub watch: AlertWatch,
    idle: bool,
    tx: Option<mpsc::Sender<ToSend>>,
    thread: Option<JoinHandle<Sent>>,
}

impl Alerter {
    /// `dir` holds `alerts.json` (see `drivesalvage_notify::config::dir`).
    /// The "drives idle" alert comes when every drive waited `idle_after`.
    /// `desktop`: false leaves out desktop notifications.
    pub fn start(
        dir: &Path,
        library: &Path,
        drives: &[PathBuf],
        idle_after: Duration,
        desktop: bool,
    ) -> Alerter {
        let min_gb = drivesalvage_notify::Target::load(dir)
            .map(|t| t.config.storage_min_gb)
            .unwrap_or(20);
        let (tx, rx) = mpsc::channel::<ToSend>();
        let dir = dir.to_owned();
        let thread = std::thread::Builder::new()
            .name("alerts".into())
            .spawn(move || {
                let mut sent = Vec::new();
                let mut send = |a: Alert| {
                    let o = if desktop {
                        drivesalvage_notify::send(&dir, &a)
                    } else {
                        match drivesalvage_notify::Target::load(&dir) {
                            Ok(mut t) => {
                                t.config.desktop = Some(false);
                                t.send(&a)
                            }
                            Err(e) => vec![drivesalvage_notify::Outcome {
                                sink: drivesalvage_notify::Sink::Ntfy,
                                ok: false,
                                detail: format!("alert settings: {e}"),
                            }],
                        }
                    };
                    sent.push((a, o));
                };
                let mut pending: Option<(Instant, Alert)> = None;
                loop {
                    let msg = match &pending {
                        Some((at, _)) => {
                            match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                                Ok(m) => Some(m),
                                Err(mpsc::RecvTimeoutError::Timeout) => None,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        None => match rx.recv() {
                            Ok(m) => Some(m),
                            Err(_) => break,
                        },
                    };
                    match msg {
                        Some(ToSend::Alert(a)) => send(a),
                        Some(ToSend::Idle(a)) => {
                            pending = a.map(|a| (Instant::now() + idle_after, a));
                        }
                        None => {
                            if let Some((_, a)) = pending.take() {
                                send(a);
                            }
                        }
                    }
                }
                sent
            })
            .ok();
        Alerter {
            watch: AlertWatch::new(library, drives, min_gb),
            idle: false,
            tx: Some(tx),
            thread,
        }
    }

    pub fn send(&self, alerts: Vec<Alert>) {
        if let Some(tx) = &self.tx {
            for a in alerts {
                let _ = tx.send(ToSend::Alert(a));
            }
        }
    }

    pub fn event(&mut self, drive: Option<usize>, e: &BatchEvent) {
        let v = self.watch.event(drive, e);
        self.send(v);
        let idle = self.watch.idle();
        if idle != self.idle {
            self.idle = idle;
            if let Some(tx) = &self.tx {
                let _ = tx.send(ToSend::Idle(idle.then(|| self.watch.idle_alert())));
            }
        }
    }

    /// Checks the free space where the library is.
    pub fn after_disc(&mut self) {
        let free = drivesalvage_notify::storage::free_bytes(&self.watch.library).ok();
        if let Some(a) = self.watch.after_disc(free) {
            self.send(vec![a]);
        }
    }

    /// Waits until every alert is out; returns what each sink did.
    pub fn finish(mut self) -> Sent {
        self.tx = None;
        self.thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(state: State) -> BatchEvent {
        BatchEvent::Done {
            id: "d1".into(),
            label: "HOLIDAY".into(),
            folder: PathBuf::from("/lib/HOLIDAY"),
            state,
            verdict: "all sectors read".into(),
            files: 3,
        }
    }

    #[test]
    fn events_to_alerts() {
        let drives = [PathBuf::from("/dev/sr-a"), PathBuf::from("/dev/sr-b")];
        let mut w = AlertWatch::new(Path::new("/lib"), &drives, 20);
        let waiting = BatchEvent::Waiting {
            state: "no disc".into(),
        };
        // Waiting at the start is not idle.
        assert!(w.event(Some(0), &waiting).is_empty());
        assert!(w.event(Some(1), &waiting).is_empty());
        assert!(!w.idle());
        let found = BatchEvent::Step {
            id: "d1".into(),
            step: "Read".into(),
        };
        assert!(w.event(Some(0), &found).is_empty());
        let a = w.event(Some(0), &done(State::Complete));
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].event, Event::DiscArchived);
        assert_eq!(a[0].drive.as_deref(), Some("/dev/sr-a"));
        assert_eq!(a[0].disc.as_deref(), Some("d1"));
        assert!(!w.idle());
        // Drive a waits again: both wait.
        assert!(w.event(Some(0), &waiting).is_empty());
        assert!(w.idle());
        assert_eq!(w.idle_alert().event, Event::DrivesIdle);
        let a = w.event(Some(1), &done(State::Damaged));
        assert_eq!(a[0].event, Event::DiscArchivedWithErrors);
        assert!(!w.idle());
        let a = w.event(
            Some(1),
            &BatchEvent::Refused {
                label: "FILM".into(),
                id: "f1".into(),
                reason: "copy-protected (CSS/CPPM)".into(),
            },
        );
        assert_eq!(a[0].event, Event::ProtectedRefused);
        let a = w.event(
            Some(1),
            &BatchEvent::Attention {
                reason: "3 discs failed".into(),
            },
        );
        assert_eq!(a[0].event, Event::DiscAttention);
        assert!(a[0].title.contains("/dev/sr-b"));
        // Drive b ended: drive a, waiting, is every drive left: idle.
        w.event(
            Some(1),
            &BatchEvent::DriveDone {
                reason: "needs attention".into(),
                attention: true,
            },
        );
        assert!(w.idle());
        let a = w.event(
            Some(0),
            &BatchEvent::Loader {
                op: "load".into(),
                kind: "jam".into(),
                error: "the robot jammed".into(),
                needs_person: true,
            },
        );
        assert_eq!(a[0].event, Event::LoaderProblem);
    }

    #[test]
    fn storage_once_until_it_recovers() {
        let mut w = AlertWatch::new(Path::new("/lib"), &[PathBuf::from("/dev/sr-a")], 20);
        assert!(w.after_disc(Some(50_000_000_000)).is_none());
        let a = w.after_disc(Some(1_000_000_000)).unwrap();
        assert_eq!(a.event, Event::StorageLow);
        assert!(w.after_disc(Some(900_000_000)).is_none());
        assert!(w.after_disc(Some(30_000_000_000)).is_none());
        assert!(w.after_disc(Some(1)).is_some());
        assert!(w.after_disc(None).is_none());
    }
}
