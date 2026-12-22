// SPDX-License-Identifier: GPL-3.0-or-later
//! Running a batch on one drive or several at once.
//!
//! Each drive gets a worker ([`worker`]): wait for a disc, take it (unless
//! `max_discs` is reached), archive it ([`engine::archive_one`]), count
//! failures in a row (a drive that fails `max_failures` discs in a row stops
//! and needs attention), and wait for the next. With several drives each
//! worker runs on a thread of its own; its events and work-log lines travel
//! over a channel to the thread that runs the batch, which calls the
//! caller's hooks, writes the batch history and the batch report, and polls
//! the caller's stop. A damaged disc in one drive never holds up the others:
//! the workers share only the decision gate and the catalogue writer's guard
//! (both held briefly) and the disc count.
//!
//! One drive runs on the caller's thread with the same worker, so a
//! single-drive batch behaves as before.
//!
//! Provenance: original code over [`super::engine`].

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use drivesalvage_archive::batch::{self, BatchReport, DriveUsed, Outcome, ReportDisc};
use drivesalvage_archive::{catalogue, clock, Library};

use super::engine::{
    self, archive_one, drive_info, quick_layout, wait_for_disc, BatchEvent, BatchHooks, DiscResult,
    Drive, Hooks, NotRead, RunArgs, Shared, SkipLine, Summary, Wait,
};

/// Builds a drive on its worker's thread (drives need not be `Send`).
pub type DriveMaker<'a> = Box<dyn FnOnce() -> Box<dyn Drive> + Send + 'a>;

/// What a worker sends to the batch's thread.
enum Msg {
    Event(usize, BatchEvent),
    Log(PathBuf, String, Value),
    Info(usize, DriveUsed),
    Disc(Box<(ReportDisc, Line)>),
    End(usize, End),
}

/// A disc's line of the summary.
enum Line {
    Archived(engine::DiscLine),
    /// Stopped by the user mid-read: in the report (it needs another pass),
    /// not among the summary's archived discs.
    Stopped(engine::DiscLine),
    Skipped(SkipLine),
    Failed(SkipLine),
    Refused(SkipLine),
}

/// Why a drive's worker ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    Stopped,
    TimedOut,
    Limit,
    Attention(String),
}

/// One drive's loop. `stop` is the batch's stop; `out` gets everything.
fn worker<D: Drive + ?Sized>(
    sh: &Shared,
    idx: usize,
    drive: &mut D,
    stop: &dyn Fn() -> bool,
    out: &mut dyn FnMut(Msg),
) {
    let a = sh.a;
    let path = drive.path().to_path_buf();
    let info = drive_info(drive);
    out(Msg::Info(idx, info.clone()));
    out(Msg::Event(idx, BatchEvent::DriveFound { info }));
    let out = std::cell::RefCell::new(out);
    let send = |m: Msg| (out.borrow_mut())(m);
    let mut events = |e: BatchEvent| send(Msg::Event(idx, e));
    let mut log = |f: &Path, ev: &str, d: Value| send(Msg::Log(f.to_path_buf(), ev.into(), d));
    let mut hooks = Hooks {
        stop,
        events: &mut events,
        log: &mut log,
    };
    let mut need_change = false;
    let mut last_layout: Option<String> = None;
    let mut failures = 0u32;
    let end = loop {
        if sh.limit_reached() {
            break End::Limit;
        }
        // Hook (not wired yet): a robot loader puts the next disc in here,
        // `drivesalvage_loader::cycle(loader, slot, &mut || archive this
        // disc)`, or implements `Drive::eject` as "swap the disc"; waiting
        // for a disc then returns at once.
        match wait_for_disc(drive, a, &mut hooks, need_change, last_layout.as_deref()) {
            Ok(Wait::Disc) => {}
            Ok(Wait::Stopped) => break End::Stopped,
            Ok(Wait::TimedOut) => break End::TimedOut,
            Err(e) => {
                (hooks.events)(BatchEvent::Attention { reason: e.clone() });
                break End::Attention(e);
            }
        }
        if !sh.take_disc() {
            break End::Limit;
        }
        last_layout = quick_layout(drive).ok().flatten();
        need_change = true;
        let time = clock::now_rfc3339();
        let started = Instant::now();
        let result = archive_one(sh, idx, drive, &mut hooks);
        let seconds = started.elapsed().as_secs_f64();
        let drive_s = path.to_string_lossy().into_owned();
        let disc = |outcome, label: &str, text: &str| ReportDisc {
            outcome,
            time: time.clone(),
            drive: drive_s.clone(),
            id: None,
            label: label.to_owned(),
            folder: None,
            state: None,
            text: text.to_owned(),
            image: None,
            image_sha256: None,
            matched: None,
            protection: None,
            seconds,
        };
        let mut failed = false;
        let mut stopped = false;
        let (rd, line) = match result {
            Ok(r @ DiscResult::Archived(_)) | Ok(r @ DiscResult::Stopped(_)) => {
                let (l, was_stopped) = match r {
                    DiscResult::Archived(l) => (l, false),
                    DiscResult::Stopped(l) => (l, true),
                    _ => unreachable!(),
                };
                let mut d = disc(Outcome::of_state(l.state), &l.label, &l.verdict);
                d.id = Some(l.id.clone());
                d.folder = Some(sh.lib.relative(&l.folder));
                d.state = Some(l.state);
                d.image = l.image.clone();
                d.image_sha256 = l.image_sha256.clone();
                d.protection = l.protection.clone();
                if was_stopped {
                    stopped = true;
                    (d, Line::Stopped(l))
                } else {
                    (d, Line::Archived(l))
                }
            }
            Ok(DiscResult::NotRead {
                line,
                why,
                id,
                protection,
            }) => {
                let outcome = match why {
                    NotRead::Duplicate => Outcome::Duplicate,
                    NotRead::Refused => Outcome::Refused,
                    // A disc the drive cannot identify is a failed load.
                    NotRead::Unreadable => Outcome::Failed,
                    NotRead::NotWanted | NotRead::Blank => Outcome::Skipped,
                };
                failed = why == NotRead::Unreadable;
                let mut d = disc(outcome, &line.label, &line.reason);
                d.id = id;
                d.matched = line.matched.clone();
                d.protection = protection;
                match why {
                    NotRead::Refused => (d, Line::Refused(line)),
                    NotRead::Unreadable => {
                        (hooks.events)(BatchEvent::Failed {
                            label: line.label.clone(),
                            error: line.reason.clone(),
                        });
                        (d, Line::Failed(line))
                    }
                    _ => (d, Line::Skipped(line)),
                }
            }
            Ok(DiscResult::Failed {
                label,
                id,
                error,
                protection,
            }) => {
                failed = true;
                (hooks.events)(BatchEvent::Failed {
                    label: label.clone(),
                    error: error.clone(),
                });
                engine::eject(a, drive, &mut hooks);
                let mut d = disc(Outcome::Failed, &label, &error);
                d.id = id;
                d.protection = protection;
                (
                    d,
                    Line::Failed(SkipLine {
                        label,
                        matched: None,
                        reason: error,
                    }),
                )
            }
            Err(e) => {
                failed = true;
                (hooks.events)(BatchEvent::Failed {
                    label: "disc".into(),
                    error: e.clone(),
                });
                engine::eject(a, drive, &mut hooks);
                (
                    disc(Outcome::Failed, "disc", &e),
                    Line::Failed(SkipLine {
                        label: "disc".into(),
                        matched: None,
                        reason: e,
                    }),
                )
            }
        };
        if let Line::Skipped(k) = &line {
            (hooks.events)(BatchEvent::Skipped {
                label: k.label.clone(),
                matched: k.matched.clone(),
                reason: k.reason.clone(),
                outcome: rd.outcome,
            });
        }
        if matches!(&line, Line::Archived(_)) && rd.outcome == Outcome::NeedsAnotherPass && stop() {
            stopped = true;
        }
        match (failed, rd.outcome) {
            (true, _) => failures += 1,
            // A blank disc, or one not on the retry list, says nothing about
            // the drive.
            (false, Outcome::Skipped) => {}
            _ => failures = 0,
        }
        send(Msg::Disc(Box::new((rd, line))));
        if let Some(m) = a.max_failures.filter(|m| failures >= *m) {
            let reason = format!(
                "{m} discs in a row could not be loaded or read in this drive; check the drive \
                 (and its discs), then start the batch again"
            );
            (hooks.events)(BatchEvent::Attention {
                reason: reason.clone(),
            });
            break End::Attention(reason);
        }
        if stopped || stop() {
            break End::Stopped;
        }
    };
    let (reason, attention) = match &end {
        End::Stopped => ("stopped".to_owned(), false),
        End::TimedOut => ("no new disc arrived".to_owned(), false),
        End::Limit => ("the batch's disc limit was reached".to_owned(), false),
        End::Attention(r) => (format!("needs attention: {r}"), true),
    };
    (hooks.events)(BatchEvent::DriveDone { reason, attention });
    send(Msg::End(idx, end));
}

/// The batch's side: hooks, summary, report and history.
struct Agg<'h, 'a> {
    hooks: &'h mut BatchHooks<'a>,
    lib: &'h Library,
    summary: Summary,
    report: BatchReport,
    ends: Vec<Option<End>>,
}

impl Agg<'_, '_> {
    fn save(&mut self) {
        if let Err(e) = batch::save(self.lib, &self.report) {
            (self.hooks.log)(
                &self.lib.root().join("batches"),
                "report-not-saved",
                json!(e),
            );
        }
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Event(i, e) => (self.hooks.events)(Some(i), e),
            Msg::Log(f, ev, d) => (self.hooks.log)(&f, &ev, d),
            Msg::Info(i, mut info) => {
                if let Some(d) = self.report.drives.get_mut(i) {
                    info.path.clone_from(&d.path);
                    info.discs = d.discs;
                    *d = info;
                }
                self.save();
            }
            // Hook (not wired yet): per-disc alerts go here, on the batch's
            // own thread: `drivesalvage_notify::send(dir, &Alert::new(..))`
            // from `rd` (outcome, drive, label); `Msg::Event` with
            // `BatchEvent::Attention` is the "drive needs attention" alert.
            Msg::Disc(b) => {
                let (rd, line) = *b;
                let mut h = json!({
                    "time": rd.time, "batch": self.report.id, "drive": rd.drive,
                    "outcome": rd.outcome, "id": rd.id, "label": rd.label, "text": rd.text,
                });
                match &line {
                    Line::Archived(l) => {
                        h["event"] = "archived".into();
                        h["state"] = json!(l.state);
                        self.summary.archived.push(l.clone());
                    }
                    Line::Stopped(l) => {
                        h["event"] = "stopped".into();
                        h["state"] = json!(l.state);
                    }
                    Line::Skipped(k) => {
                        h["event"] = "skipped".into();
                        h["matched"] = json!(k.matched);
                        self.summary.skipped.push(k.clone());
                    }
                    Line::Failed(k) => {
                        h["event"] = "failed".into();
                        self.summary.failed.push(k.clone());
                    }
                    Line::Refused(k) => {
                        h["event"] = "refused".into();
                        self.summary.refused.push(k.clone());
                    }
                }
                let _ = self.lib.log_batch(&h);
                self.report.push(rd);
                self.save();
            }
            Msg::End(i, end) => {
                if let End::Attention(r) = &end {
                    if let Some(d) = self.report.drives.get_mut(i) {
                        d.attention = Some(r.clone());
                    }
                }
                if let Some(e) = self.ends.get_mut(i) {
                    *e = Some(end);
                }
            }
        }
    }
}

/// Opens the library, takes its lock and starts the report; then `body`
/// runs the workers, feeding [`Agg::handle`]; then the batch is closed.
fn batch_frame(
    a: &RunArgs,
    hooks: &mut BatchHooks,
    body: &mut dyn FnMut(&Shared, &mut Agg, &AtomicBool),
) -> Result<Summary, String> {
    if a.drives.is_empty() {
        return Err("no drive given".into());
    }
    let lib = Library::open(&a.library, !a.retry_only)?;
    let _lock = lib.lock(if a.retry_only {
        "archive retry"
    } else {
        "archive run"
    })?;
    let kind = if a.retry_only { "retry" } else { "run" };
    let mut report = BatchReport::new(
        batch::new_id(&lib),
        kind,
        format!("{} {}", crate::TOOL, crate::VERSION),
    );
    report.name = a.name.clone().filter(|n| !n.trim().is_empty());
    report.notes = a.notes.clone().filter(|n| !n.trim().is_empty());
    report.preset = a.preset.clone();
    report.settings = a.settings_json();
    report.drives = a
        .drives
        .iter()
        .map(|p| DriveUsed {
            path: p.to_string_lossy().into_owned(),
            ..DriveUsed::default()
        })
        .collect();
    let report_path = batch::dir(&lib).join(format!("{}.json", report.id));
    let summary = Summary {
        library: lib.root().to_owned(),
        batch: report.id.clone(),
        report: report_path.clone(),
        ..Summary::default()
    };
    (hooks.events)(
        None,
        BatchEvent::BatchStarted {
            batch: report.id.clone(),
            name: report.name.clone(),
            kind,
            drives: a.drives.clone(),
        },
    );
    let namer = hooks.namer;
    let mut agg = Agg {
        hooks,
        lib: &lib,
        summary,
        report,
        ends: vec![None; a.drives.len()],
    };
    agg.save();
    let stop_flag = AtomicBool::new(false);
    let mut nothing_to_retry = None;
    if a.retry_only {
        let cat = catalogue::Catalogue::load(&lib)?;
        let wanted = cat.retry_list().iter().any(|e| {
            a.only_disc
                .as_deref()
                .is_none_or(|o| e.record.id.starts_with(o))
        });
        if !wanted {
            nothing_to_retry = Some(match &a.only_disc {
                Some(id) => format!("{id} is not on the \"needs another pass\" list"),
                None => "no disc needs another pass".into(),
            });
        }
    }
    let sh = Shared {
        a,
        lib: &lib,
        busy: Mutex::new(Vec::new()),
        cat: Mutex::new(()),
        taken: AtomicU32::new(0),
        namer,
    };
    if nothing_to_retry.is_none() {
        body(&sh, &mut agg, &stop_flag);
    }
    let user_stop = stop_flag.load(Ordering::SeqCst) || (agg.hooks.stop)();
    let ends: Vec<End> = agg.ends.iter().flatten().cloned().collect();
    let taken = sh.taken.load(Ordering::SeqCst);
    let attention: Vec<&String> = ends
        .iter()
        .filter_map(|e| match e {
            End::Attention(r) => Some(r),
            _ => None,
        })
        .collect();
    let ended = if let Some(r) = nothing_to_retry {
        r
    } else if user_stop || ends.contains(&End::Stopped) {
        "stopped".to_owned()
    } else if ends.contains(&End::Limit) {
        format!("{taken} disc{} done", if taken == 1 { "" } else { "s" })
    } else if !attention.is_empty() && attention.len() == ends.len() {
        if ends.len() == 1 {
            format!("the drive needs attention: {}", attention[0])
        } else {
            "every drive needs attention".to_owned()
        }
    } else {
        "no new disc arrived".to_owned()
    };
    let retry_list: Vec<String> = catalogue::Catalogue::load(&lib)?
        .retry_list()
        .iter()
        .map(|e| e.record.id.clone())
        .collect();
    agg.summary.ended = ended.clone();
    agg.summary.needs_another_pass = retry_list.clone();
    agg.report.ended = Some(clock::now_rfc3339());
    agg.report.reason = Some(ended);
    agg.report.needs_another_pass = retry_list;
    agg.save();
    agg.summary.drives = agg.report.drives.clone();
    let report = Box::new(agg.report.clone());
    // Hook (not wired yet): the batch-end alert, `drivesalvage_notify::send`
    // with the report (or `engine::batch_ended_json`), goes here.
    (agg.hooks.events)(
        None,
        BatchEvent::BatchEnded {
            report,
            library: lib.root().to_owned(),
            path: report_path,
        },
    );
    Ok(agg.summary)
}

/// Runs a batch on one drive, on this thread: disc after disc until
/// stopped, `max_discs` are done, no disc arrives within `wait_seconds`, or
/// the drive needs attention. A disc that fails is reported and the batch
/// goes on. `a.drives` names the drive in the report (its first entry).
pub fn run_batch<D: Drive + ?Sized>(
    a: &RunArgs,
    drive: &mut D,
    hooks: &mut BatchHooks,
) -> Result<Summary, String> {
    let stop = hooks.stop;
    batch_frame(a, hooks, &mut |sh, agg, _flag| {
        worker(sh, 0, drive, stop, &mut |m| agg.handle(m));
    })
}

/// Runs a batch on several drives at once, one worker thread per drive
/// (made by its [`DriveMaker`] on that thread). The hooks are called on this
/// thread; `hooks.stop` is polled every 100 ms.
pub fn run_drives(
    a: &RunArgs,
    makers: Vec<DriveMaker>,
    hooks: &mut BatchHooks,
) -> Result<Summary, String> {
    if makers.len() != a.drives.len() {
        return Err(format!(
            "{} drives given, {} made",
            a.drives.len(),
            makers.len()
        ));
    }
    let user_stop = hooks.stop;
    let mut makers: Vec<Option<DriveMaker>> = makers.into_iter().map(Some).collect();
    batch_frame(a, hooks, &mut |sh, agg, flag| {
        let (tx, rx) = mpsc::channel::<Msg>();
        std::thread::scope(|s| {
            for (i, mk) in makers.iter_mut().enumerate() {
                let Some(mk) = mk.take() else { continue };
                let tx = tx.clone();
                s.spawn(move || {
                    let stop = || flag.load(Ordering::SeqCst);
                    let mut out = |m: Msg| {
                        let _ = tx.send(m);
                    };
                    let r = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        let mut d = mk();
                        worker(sh, i, &mut *d, &stop, &mut out);
                    }));
                    if r.is_err() {
                        let why =
                            "the drive's worker failed (an internal error); see the log".to_owned();
                        let _ = tx.send(Msg::Event(
                            i,
                            BatchEvent::Attention {
                                reason: why.clone(),
                            },
                        ));
                        let _ = tx.send(Msg::End(i, End::Attention(why)));
                    }
                });
            }
            drop(tx);
            loop {
                if user_stop() {
                    flag.store(true, Ordering::SeqCst);
                }
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(m) => agg.handle(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    })
}

/// Runs a batch on the real (or vhba) drives of `a.drives`: on this thread
/// for one drive, one thread per drive for several.
#[cfg(target_os = "linux")]
pub fn run_linux(a: &RunArgs, hooks: &mut BatchHooks) -> Result<Summary, String> {
    use super::engine::LinuxDrive;
    if a.drives.len() == 1 {
        let mut d = LinuxDrive {
            path: a.drives[0].clone(),
            timeout_s: a.timeout_s,
        };
        return run_batch(a, &mut d, hooks);
    }
    let makers: Vec<DriveMaker> = a
        .drives
        .iter()
        .map(|p| {
            let (path, timeout_s) = (p.clone(), a.timeout_s);
            Box::new(move || Box::new(LinuxDrive { path, timeout_s }) as Box<dyn Drive>)
                as DriveMaker
        })
        .collect();
    run_drives(a, makers, hooks)
}
