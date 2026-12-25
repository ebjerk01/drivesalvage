// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disc backup page's state machine, free of any toolkit: drives and the
//! disc in the selected one, the options, the job's phase, progress, map,
//! log and result. The app feeds it backend messages and renders it
//! (src/app.rs); the tests drive it directly.
//!
//! Phases: Idle → Running → (Cancelling →) Done | Damaged | Stopped → Idle
//! (New backup) or Running again (Read damaged areas again, Re-export).
//! Only one worker operation runs at a time: a start, retry, export or
//! eject is refused while a job runs.
//!
//! Provenance: original code; the behaviour is that of the 1.0.0-rc2
//! desktop app's Disc backup page (docs/GUI.md, History).
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use crate::backend::{BackupRequest, DiscInfo, DriveInfo, Event, Outcome, Progress};
use crate::human;
use crate::map::{Cell, SectorMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Running,
    Cancelling,
    /// Finished, every file intact.
    Done,
    /// Finished with damage.
    Damaged,
    /// Cancelled or failed.
    Stopped,
}

impl Phase {
    pub fn busy(self) -> bool {
        matches!(self, Phase::Running | Phase::Cancelling)
    }

    pub fn finished(self) -> bool {
        matches!(self, Phase::Done | Phase::Damaged | Phase::Stopped)
    }
}

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// A new backup into a new job folder.
    New,
    /// Read the failed sectors of the current project again.
    Retry,
    /// Write the image and reports again from the project, without a disc.
    Export,
}

/// Tone of a log line or message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Good,
    Warn,
    Bad,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub time: String,
    pub text: String,
    pub tone: Tone,
}

/// The most log lines kept on screen (the work log file has all).
pub const LOG_LINES: usize = 400;

/// A message for the user when something ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, Default)]
pub struct Backup {
    pub drives: Vec<DriveInfo>,
    /// The drive list was read at least once.
    pub listed: bool,
    pub selected: Option<usize>,
    pub disc: Option<DiscInfo>,
    /// Why there is no disc ("Insert a disc", a probe error).
    pub disc_message: String,
    /// Probe failures in a row: a busy drive fails one now and then, so the
    /// disc shown is kept until two fail.
    misses: u32,
    pub folder: Option<PathBuf>,
    pub passes: u32,
    pub extract: bool,
    pub eject: bool,
    pub phase: Phase,
    /// The job in progress (or last run) reads a disc.
    pub reading: bool,
    pub project: Option<PathBuf>,
    /// The project has unreadable sectors (Read damaged areas again).
    pub failed: bool,
    pub step: String,
    pub progress: Option<Progress>,
    pub map: Option<SectorMap>,
    pub log: Vec<LogEntry>,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    /// Bumped whenever the map changes, so the view knows to redraw.
    pub map_version: u64,
    /// Something asked the user's attention on this drive (a failed job).
    pub attention: bool,
    pub ejecting: bool,
    /// A drive another page chose (Diagnose's next step): selected when
    /// it is in the list.
    pub prefer: Option<PathBuf>,
}

impl Backup {
    pub fn new(folder: Option<PathBuf>, passes: u32, extract: bool, eject: bool) -> Backup {
        Backup {
            folder,
            passes: passes.clamp(1, 99),
            extract,
            eject,
            disc_message: "Checking optical drives…".into(),
            ..Backup::default()
        }
    }

    pub fn selected_drive(&self) -> Option<&DriveInfo> {
        self.selected.and_then(|i| self.drives.get(i))
    }

    /// A new drive list. Keeps the selected drive when it is still there.
    pub fn set_drives(&mut self, list: Vec<DriveInfo>) {
        let current = self.selected_drive().map(|d| d.device.clone());
        self.drives = list;
        self.listed = true;
        if let Some(i) = self.preferred() {
            self.prefer = None;
            self.selected = Some(i);
            self.disc = None;
            self.misses = 0;
            self.disc_message = "Checking the drive…".into();
            return;
        }
        self.selected = current
            .and_then(|c| self.drives.iter().position(|d| d.device == c))
            .or(if self.drives.is_empty() {
                None
            } else {
                Some(0)
            });
        if self.drives.is_empty() {
            self.disc = None;
            self.disc_message = "No optical drive found".into();
        }
        if self
            .disc
            .as_ref()
            .is_some_and(|d| Some(&d.device) != self.selected_drive().map(|s| &s.device))
        {
            self.disc = None;
        }
    }

    /// The answer of a probe of `device`.
    pub fn probed(&mut self, device: &Path, result: Result<DiscInfo, String>) {
        if self.selected_drive().map(|d| d.device.as_path()) != Some(device) {
            return;
        }
        match result {
            Ok(d) => {
                self.misses = 0;
                self.disc = Some(d);
            }
            Err(e) => {
                self.misses += 1;
                if self.misses >= 2 || self.disc.is_none() {
                    self.disc = None;
                    self.disc_message = e;
                }
            }
        }
    }

    /// Pick a drive; returns whether it changed.
    fn preferred(&self) -> Option<usize> {
        if self.phase.busy() {
            return None;
        }
        let p = self.prefer.as_ref()?;
        self.drives.iter().position(|d| &d.device == p)
    }

    /// Select the drive `device` (from another page). When it is not
    /// listed yet it is selected as soon as it is; a running job keeps its
    /// drive. Returns whether the selection changed (probe it then).
    pub fn select_device(&mut self, device: &Path) -> bool {
        if self.phase.busy() {
            return false;
        }
        match self.drives.iter().position(|d| d.device == device) {
            Some(i) => {
                self.prefer = None;
                self.select(i)
            }
            None => {
                self.prefer = Some(device.to_owned());
                false
            }
        }
    }

    pub fn select(&mut self, i: usize) -> bool {
        if self.phase.busy() || i >= self.drives.len() || self.selected == Some(i) {
            return false;
        }
        self.selected = Some(i);
        self.disc = None;
        self.misses = 0;
        self.disc_message = "Checking the drive…".into();
        true
    }

    /// Why Start backup is not possible now, or `None` when it is.
    pub fn start_blocker(&self) -> Option<&'static str> {
        if self.phase.busy() || self.ejecting {
            Some("A job is running")
        } else if self.folder.is_none() {
            Some("Choose a backup folder first")
        } else if self.selected_drive().is_none() {
            Some("Connect an optical drive")
        } else if self.disc.is_none() {
            Some("Insert a disc with data")
        } else {
            None
        }
    }

    /// The page's state (the header chip), in the app's one vocabulary.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle => Status::idle(
                self.listed && self.drives.is_empty(),
                self.start_blocker().is_none(),
            ),
            Phase::Running => Status::Working,
            Phase::Cancelling => Status::Stopping,
            // Every file intact, but sectors outside the files unreadable:
            // the image still lost something.
            Phase::Done => Status::finished(self.failed),
            Phase::Damaged => Status::Damaged,
            // Stopped by an error, not by the user.
            Phase::Stopped if self.attention => Status::Failed,
            Phase::Stopped => Status::Stopped,
        }
    }

    pub fn can_retry(&self) -> bool {
        !self.phase.busy() && self.project.is_some() && self.failed && self.disc.is_some()
    }

    pub fn can_export(&self) -> bool {
        !self.phase.busy() && self.project.is_some()
    }

    pub fn can_eject(&self) -> bool {
        !self.phase.busy() && !self.ejecting && self.selected_drive().is_some()
    }

    pub fn result_folder(&self) -> Option<&Path> {
        self.outcome.as_ref().map(|o| o.folder.as_path())
    }

    fn now() -> String {
        human::clock::time()
    }

    pub fn note(&mut self, text: impl Into<String>, tone: Tone) {
        self.log.push(LogEntry {
            time: Self::now(),
            text: text.into(),
            tone,
        });
        if self.log.len() > LOG_LINES {
            let extra = self.log.len() - LOG_LINES;
            self.log.drain(..extra);
        }
    }

    /// Starts a job: checks it can run, creates the job folder of a new
    /// backup with `make_job`, and returns what the worker should run.
    pub fn begin(
        &mut self,
        kind: JobKind,
        make_job: &mut dyn FnMut(&Path, &str) -> Result<PathBuf, String>,
    ) -> Result<BackupRequest, String> {
        if self.phase.busy() || self.ejecting {
            return Err("A job is running".into());
        }
        let device = self
            .selected_drive()
            .map(|d| d.device.clone())
            .unwrap_or_default();
        let (project, label, read) = match kind {
            JobKind::New => {
                if let Some(why) = self.start_blocker() {
                    return Err(why.into());
                }
                let disc = self.disc.as_ref().ok_or("Insert a disc with data")?;
                let base = self.folder.as_ref().ok_or("Choose a backup folder first")?;
                let folder = make_job(base, &disc.label)?;
                (folder.join("disc.dsr"), disc.title(), true)
            }
            JobKind::Retry | JobKind::Export => {
                let p = self.project.clone().ok_or("Open a project first")?;
                if kind == JobKind::Retry && self.disc.is_none() {
                    return Err("Insert the original disc first".into());
                }
                let label = p
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .map(job_label)
                    .unwrap_or_else(|| "disc".into());
                (p, label, kind == JobKind::Retry)
            }
        };
        self.phase = Phase::Running;
        self.reading = read;
        self.project = Some(project.clone());
        self.outcome = None;
        self.error = None;
        self.progress = None;
        self.attention = false;
        self.step = if read {
            "Reading the disc…".into()
        } else {
            "Exporting…".into()
        };
        if kind == JobKind::New {
            self.map = None;
            self.log.clear();
            self.map_version += 1;
        }
        self.note(
            match kind {
                JobKind::New => {
                    format!("New backup of {} into {}", label, display_parent(&project))
                }
                JobKind::Retry => "Reading the damaged areas again".into(),
                JobKind::Export => "Re-exporting the project".into(),
            },
            Tone::Accent,
        );
        Ok(BackupRequest {
            project,
            label,
            device,
            read,
            extract: self.extract,
            passes: self.passes,
        })
    }

    /// Ask the running job to stop; returns whether one was running.
    pub fn cancel(&mut self) -> bool {
        if self.phase != Phase::Running {
            return false;
        }
        self.phase = Phase::Cancelling;
        self.step = "Stopping after the current read…".into();
        self.note("Cancel asked: stopping after the current read", Tone::Warn);
        true
    }

    /// Back to the options after a result.
    pub fn new_backup(&mut self) {
        if self.phase.busy() {
            return;
        }
        self.phase = Phase::Idle;
        self.step.clear();
        self.progress = None;
    }

    /// An earlier project chosen with Open project…
    pub fn open_project(&mut self, p: &Path) -> Result<(), String> {
        if self.phase.busy() {
            return Err("A job is running".into());
        }
        if p.extension().and_then(|e| e.to_str()) != Some("dsr") {
            return Err("Choose the disc.dsr folder inside a backup's job folder".into());
        }
        self.project = Some(p.to_owned());
        self.failed = true;
        self.outcome = None;
        self.phase = Phase::Stopped;
        self.step.clear();
        self.note(
            format!(
                "Project {} opened: insert the original disc to read damaged areas again, or re-export",
                p.display()
            ),
            Tone::Neutral,
        );
        Ok(())
    }

    /// Apply a job event. Returns a notice when the job ended.
    pub fn apply(&mut self, ev: Event) -> Option<Notice> {
        match ev {
            Event::Step(s) => {
                self.step = s;
                None
            }
            Event::Log(text) => {
                let tone = if text.contains("unreadable") {
                    Tone::Warn
                } else if text.starts_with('▸') {
                    Tone::Accent
                } else {
                    Tone::Neutral
                };
                self.note(text, tone);
                None
            }
            Event::Progress(p) => {
                if let Some(m) = &mut self.map {
                    m.position = p.lba;
                }
                self.progress = Some(p);
                None
            }
            Event::MapReset(m) => {
                self.map = Some(m);
                self.map_version += 1;
                None
            }
            Event::Map(deltas) => {
                if let Some(m) = &mut self.map {
                    for (r, c) in deltas {
                        m.set(r, c);
                    }
                    self.map_version += 1;
                }
                None
            }
            Event::Finished(result) => Some(self.finish(result)),
        }
    }

    fn finish(&mut self, result: Result<Outcome, String>) -> Notice {
        let cancelled = self.phase == Phase::Cancelling;
        if let Some(m) = &mut self.map {
            m.position = None;
        }
        self.disc = if self.reading { None } else { self.disc.take() };
        self.misses = 0;
        match result {
            Ok(o) => {
                self.failed = o.failed > 0;
                self.phase = if o.clean && o.failed == 0 {
                    Phase::Done
                } else if o.clean {
                    // Unreadable sectors outside all files.
                    Phase::Done
                } else {
                    Phase::Damaged
                };
                if let Some(m) = &o.map {
                    self.map = Some(m.clone());
                    self.map_version += 1;
                }
                let tone = if self.phase == Phase::Done {
                    Tone::Good
                } else {
                    Tone::Warn
                };
                self.note(format!("Finished: {}", o.verdict), tone);
                self.note(format!("Saved in {}", o.folder.display()), Tone::Neutral);
                let notice = Notice {
                    text: if self.phase == Phase::Done {
                        format!("Backup finished: {}", o.verdict)
                    } else {
                        format!("Backup finished with damage: {}", o.verdict)
                    },
                    tone,
                };
                self.step = "Finished".into();
                self.outcome = Some(o);
                notice
            }
            Err(e) => {
                self.phase = Phase::Stopped;
                self.failed = true;
                self.attention = !cancelled;
                self.step = if cancelled {
                    "Cancelled".into()
                } else {
                    "Stopped".into()
                };
                self.note(e.clone(), if cancelled { Tone::Warn } else { Tone::Bad });
                self.error = Some(e.clone());
                Notice {
                    text: if cancelled {
                        "Backup cancelled; the project keeps everything read so far".into()
                    } else {
                        format!("Backup stopped: {e}")
                    },
                    tone: if cancelled { Tone::Warn } else { Tone::Bad },
                }
            }
        }
    }

    /// The phase as the UI shows it.
    pub fn progress_fraction(&self) -> f32 {
        match (&self.progress, self.phase) {
            (Some(p), _) if p.total > 0 => (p.done as f64 / p.total as f64) as f32,
            (_, Phase::Running) => -1.0,
            _ => -1.0,
        }
    }

    /// "Pass 2 of 3 · 1 234 of 5 678 sectors".
    pub fn progress_text(&self) -> String {
        match &self.progress {
            Some(p) => format!(
                "Pass {} of {} · {} of {} {}",
                p.pass,
                p.passes,
                human::count(p.done),
                human::count(p.total),
                if p.pass > 1 { "retries" } else { "sectors" }
            ),
            None => String::new(),
        }
    }

    /// The live figures while reading: label, value, tone.
    pub fn live_stats(&self) -> Vec<(String, String, Tone)> {
        let p = self.progress.unwrap_or_default();
        let pct = if p.total > 0 {
            format!("{:.1}%", p.done as f64 * 100.0 / p.total as f64)
        } else {
            "–".into()
        };
        let unreadable = self
            .map
            .as_ref()
            .map(|m| {
                let c = m.counts();
                c[Cell::Bad.index()] + c[Cell::Pending.index()]
            })
            .unwrap_or(p.failed);
        vec![
            ("READ".into(), pct, Tone::Accent),
            (
                "FAILED".into(),
                human::count(unreadable),
                if unreadable > 0 {
                    Tone::Warn
                } else {
                    Tone::Good
                },
            ),
            ("SPEED".into(), human::rate(p.bytes_per_s), Tone::Neutral),
            ("TIME LEFT".into(), human::duration(p.eta_s), Tone::Neutral),
        ]
    }

    /// The result figures.
    pub fn result_stats(&self) -> Vec<(String, String, Tone)> {
        let Some(o) = &self.outcome else {
            return Vec::new();
        };
        let s = &o
            .report
            .as_ref()
            .map(|r| r["summary"].clone())
            .unwrap_or_default();
        let n = |k: &str| s[k].as_u64().unwrap_or(0);
        let mut v = vec![
            (
                "UNREADABLE".into(),
                human::count(o.failed),
                if o.failed > 0 { Tone::Warn } else { Tone::Good },
            ),
            (
                "RECOVERED".into(),
                format!(
                    "{:.3}%",
                    o.sectors.saturating_sub(o.failed) as f64 * 100.0 / o.sectors.max(1) as f64
                ),
                Tone::Neutral,
            ),
        ];
        if o.report.is_some() {
            v.push((
                "FILES INTACT".into(),
                human::count(n("intact_files")),
                Tone::Good,
            ));
            v.push((
                "FILES DAMAGED".into(),
                human::count(n("damaged_files")),
                if n("damaged_files") > 0 {
                    Tone::Warn
                } else {
                    Tone::Neutral
                },
            ));
        }
        if o.seconds > 0.0 {
            v.push(("TIME".into(), human::duration(o.seconds), Tone::Neutral));
        }
        v
    }

    /// The disc figures.
    pub fn disc_stats(&self) -> Vec<(String, String, Tone)> {
        let Some(d) = &self.disc else {
            return Vec::new();
        };
        vec![
            ("SIZE".into(), human::bytes(d.bytes()), Tone::Neutral),
            ("SECTORS".into(), human::count(d.blocks), Tone::Neutral),
            (
                "READ AS".into(),
                if d.sector_size == 2352 {
                    "raw 2352 B".into()
                } else {
                    "2048 B".into()
                },
                Tone::Neutral,
            ),
            (
                "SESSIONS".into(),
                format!("{} · {}", d.sessions, d.status),
                Tone::Neutral,
            ),
        ]
    }

    /// What the drive card says about the selected drive.
    pub fn drive_state(&self, i: usize) -> (String, Tone, bool, f32) {
        let selected = self.selected == Some(i);
        if selected && self.phase.busy() {
            let what = if self.reading { "Reading" } else { "Exporting" };
            let text = match (&self.progress, self.phase) {
                (_, Phase::Cancelling) => "Stopping…".to_owned(),
                (Some(p), _) => format!("{what} · pass {}/{}", p.pass, p.passes),
                (None, _) => format!("{what}…"),
            };
            return (text, Tone::Accent, true, self.progress_fraction());
        }
        if selected && self.attention {
            return ("Needs attention".into(), Tone::Bad, false, -1.0);
        }
        if selected {
            return match (&self.disc, self.phase) {
                (_, Phase::Damaged | Phase::Done) => {
                    let st = self.status();
                    (st.label().into(), st.tone(), false, -1.0)
                }
                // "Ready" only when Start backup is enabled.
                (Some(_), _) if self.start_blocker().is_none() => {
                    ("Ready".into(), Tone::Accent, false, -1.0)
                }
                (Some(_), _) => ("Disc inserted".into(), Tone::Neutral, false, -1.0),
                (None, _) => (self.disc_message.clone(), Tone::Unknown, false, -1.0),
            };
        }
        ("Idle".into(), Tone::Unknown, false, -1.0)
    }
}

/// The disc label part of a job folder name `LABEL-YYYYMMDD-HHMMSS`.
pub fn job_label(folder_name: &str) -> String {
    let parts: Vec<&str> = folder_name.rsplitn(3, '-').collect();
    match parts.as_slice() {
        [time, date, label]
            if time.len() == 6
                && date.len() == 8
                && time.bytes().chain(date.bytes()).all(|b| b.is_ascii_digit()) =>
        {
            (*label).to_owned()
        }
        _ => folder_name.to_owned(),
    }
}

fn display_parent(project: &Path) -> String {
    project
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::demo::{demo_disc, demo_drives, demo_outcome, simulate};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn ready() -> Backup {
        let mut b = Backup::new(Some("/backups".into()), 3, true, true);
        b.set_drives(demo_drives());
        b.probed(Path::new("/dev/sr1"), Ok(demo_disc()));
        b
    }

    fn job(base: &Path, label: &str) -> Result<PathBuf, String> {
        Ok(base.join(format!("{label}-20261222-101500")))
    }

    #[test]
    fn start_needs_a_folder_a_drive_and_a_disc() {
        let mut b = Backup::new(None, 3, true, true);
        assert_eq!(b.start_blocker(), Some("Choose a backup folder first"));
        b.folder = Some("/backups".into());
        assert_eq!(b.start_blocker(), Some("Connect an optical drive"));
        b.set_drives(demo_drives());
        assert_eq!(b.selected, Some(0));
        assert_eq!(b.start_blocker(), Some("Insert a disc with data"));
        b.probed(Path::new("/dev/sr1"), Ok(demo_disc()));
        assert_eq!(b.start_blocker(), None);
        assert!(b.begin(JobKind::Retry, &mut job).is_err());
    }

    #[test]
    fn another_page_chooses_the_drive() {
        let mut b = Backup::new(Some("/backups".into()), 3, true, true);
        // Not listed yet: chosen as soon as it is.
        assert!(!b.select_device(Path::new("/dev/sr2")));
        b.set_drives(demo_drives());
        assert_eq!(b.selected_drive().unwrap().device, Path::new("/dev/sr2"));
        assert!(b.prefer.is_none());
        // A later list keeps it; choosing the listed other one selects it.
        b.set_drives(demo_drives());
        assert_eq!(b.selected, Some(1));
        assert!(b.select_device(Path::new("/dev/sr1")));
        assert_eq!(b.selected, Some(0));
        assert!(!b.select_device(Path::new("/dev/sr1")));
    }

    #[test]
    fn a_failed_probe_keeps_the_disc_once() {
        let mut b = ready();
        b.probed(Path::new("/dev/sr1"), Err("busy".into()));
        assert!(b.disc.is_some());
        b.probed(Path::new("/dev/sr1"), Err("Insert a disc".into()));
        assert!(b.disc.is_none());
        assert_eq!(b.disc_message, "Insert a disc");
        // Answers for another drive are ignored.
        b.probed(Path::new("/dev/sr2"), Ok(demo_disc()));
        assert!(b.disc.is_none());
    }

    #[test]
    fn a_backup_runs_to_a_damaged_result_and_retries() {
        let mut b = ready();
        let req = b.begin(JobKind::New, &mut job).unwrap();
        assert_eq!(
            req.project,
            Path::new("/backups/HOLIDAY_2024-20261222-101500/disc.dsr")
        );
        assert!(req.read && req.extract);
        assert_eq!(b.phase, Phase::Running);
        assert_eq!(b.start_blocker(), Some("A job is running"));
        assert!(b.begin(JobKind::New, &mut job).is_err());
        assert!(!b.select(1), "no drive change while reading");
        let stop = AtomicBool::new(false);
        let map = simulate(
            3,
            1.0,
            crate::backend::demo::DEMO_BLOCKS / 20,
            Duration::ZERO,
            &stop,
            &mut |e| {
                assert!(b.apply(e).is_none());
            },
        )
        .unwrap();
        assert!(b.progress_fraction() > 0.99);
        assert_eq!(b.drive_state(0).1, Tone::Accent);
        let n = b
            .apply(Event::Finished(Ok(demo_outcome(
                map,
                Path::new("/backups/x"),
            ))))
            .unwrap();
        assert_eq!(n.tone, Tone::Warn);
        assert_eq!(b.phase, Phase::Damaged);
        assert!(b.failed);
        assert_eq!(b.result_stats()[0].1, "15\u{2009}064");
        // The disc must be checked again before a retry.
        assert!(!b.can_retry());
        assert!(b.can_export());
        b.probed(Path::new("/dev/sr1"), Ok(demo_disc()));
        assert!(b.can_retry());
        let again = b.begin(JobKind::Retry, &mut job).unwrap();
        assert_eq!(again.project, req.project);
        assert_eq!(again.label, "HOLIDAY_2024");
        assert!(again.read);
        // Cancel, then the worker reports the stop.
        assert!(b.cancel());
        assert!(!b.cancel());
        assert_eq!(b.phase, Phase::Cancelling);
        let n = b.apply(Event::Finished(Err("Cancelled".into()))).unwrap();
        assert_eq!(n.tone, Tone::Warn);
        assert_eq!(b.phase, Phase::Stopped);
        assert!(!b.attention, "a cancel is not a failure");
        let export = b.begin(JobKind::Export, &mut job).unwrap();
        assert!(!export.read);
        let n = b.apply(Event::Finished(Err("disk full".into()))).unwrap();
        assert_eq!(n.tone, Tone::Bad);
        assert!(b.attention);
        assert_eq!(b.drive_state(0).0, "Needs attention");
        b.new_backup();
        assert_eq!(b.phase, Phase::Idle);
    }

    #[test]
    fn projects_and_labels() {
        let mut b = ready();
        assert!(b.open_project(Path::new("/x/not-a-project")).is_err());
        b.open_project(Path::new("/b/MY_DISC-20261201-090000/disc.dsr"))
            .unwrap();
        assert!(b.can_retry() && b.can_export());
        let r = b.begin(JobKind::Export, &mut job).unwrap();
        assert_eq!(r.label, "MY_DISC");
        assert_eq!(job_label("A-B-20261201-090000"), "A-B");
        assert_eq!(job_label("plain"), "plain");
        assert_eq!(job_label("x-1234-56"), "x-1234-56");
    }

    #[test]
    fn the_log_is_bounded() {
        let mut b = ready();
        for i in 0..1000 {
            b.note(format!("line {i}"), Tone::Neutral);
        }
        assert_eq!(b.log.len(), LOG_LINES);
        assert_eq!(b.log.last().unwrap().text, "line 999");
    }
}
