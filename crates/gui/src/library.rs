// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disc library page's state: the library folder and its catalogue
//! (search, the selected disc, its bit-rot check status), the batch console
//! (one card per drive and the queue of discs, from appcore's
//! `library::BatchView`), the batch settings and presets, the batch
//! reports, the library check and the background service's status.
//! Toolkit-free; every text and state comes from appcore.
//!
//! Provenance: original code over appcore's `library`, `library_check`,
//! `library_view` and `service_client`.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use drivesalvage::archive::{BatchEvent, OnDuplicate, ProtectionPolicy};
use drivesalvage_appcore::library::{
    disc_line, BatchOptions, BatchView, DriveState, Effect, QueueRow, ReportView,
};
use drivesalvage_appcore::library_check::Choice;
use drivesalvage_appcore::library_view::{check_line, CheckSummary};
use drivesalvage_appcore::service_client::Status;
use drivesalvage_archive::batch::Outcome;
use drivesalvage_archive::check::LastCheck;
use drivesalvage_archive::preset::Preset;
use drivesalvage_archive::{Entry, State};
use jiff::Timestamp;

use crate::backup::Tone;
use crate::drives::{Device, Kind};

/// What a library holds, read on a worker thread.
#[derive(Debug, Clone, Default)]
pub struct LibraryData {
    pub entries: Vec<Entry>,
    pub checks: BTreeMap<String, LastCheck>,
    /// (id, title, subtitle), newest first.
    pub reports: Vec<(String, String, String)>,
    pub presets: Vec<Preset>,
    /// An earlier library check that did not finish.
    pub unfinished: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Running,
    Stopping,
    /// Every disc archived (or skipped as a duplicate).
    Done,
    /// A disc failed, needs another pass, or a drive needs attention.
    Problems,
    Failed,
}

/// The duplicate choices, in their order on the page.
pub const DUPLICATES: [(&str, OnDuplicate); 3] = [
    ("Auto", OnDuplicate::Auto),
    ("Skip", OnDuplicate::Skip),
    ("Copy", OnDuplicate::Copy),
];

/// A batch outcome's tone and badge word.
pub fn outcome_look(o: Outcome) -> (Tone, &'static str) {
    match o {
        Outcome::Done => (Tone::Good, "DONE"),
        Outcome::DoneWithErrors => (Tone::Warn, "ERRORS"),
        Outcome::NeedsAnotherPass => (Tone::Warn, "AGAIN"),
        Outcome::Failed => (Tone::Bad, "FAILED"),
        Outcome::Refused => (Tone::Unknown, "REFUSED"),
        Outcome::Duplicate => (Tone::Neutral, "DUPLICATE"),
        Outcome::Skipped => (Tone::Neutral, "SKIPPED"),
    }
}

/// A drive card's tone and whether its light is busy.
pub fn card_look(s: DriveState) -> (Tone, bool) {
    match s {
        DriveState::Starting => (Tone::Unknown, true),
        DriveState::Waiting => (Tone::Neutral, false),
        DriveState::Working => (Tone::Accent, true),
        DriveState::Finished => (Tone::Good, false),
        DriveState::Attention => (Tone::Bad, false),
    }
}

fn state_look(s: State) -> (Tone, &'static str) {
    match s {
        State::Complete => (Tone::Good, "COMPLETE"),
        State::Damaged => (Tone::Warn, "DAMAGED"),
        State::Interrupted => (Tone::Warn, "INTERRUPTED"),
    }
}

#[derive(Debug, Default)]
pub struct Library {
    pub root: Option<PathBuf>,
    pub loading: bool,
    pub error: Option<String>,
    pub data: Option<LibraryData>,
    // The catalogue.
    pub query: String,
    shown: Vec<usize>,
    selected: Option<usize>,
    // The reports.
    report_sel: Option<usize>,
    pub report: Option<Result<ReportView, String>>,
    pub report_loading: bool,
    // The drives and the batch settings.
    pub drives: Vec<Device>,
    pub use_drive: Vec<bool>,
    pub duplicate: usize,
    pub refuse_protected: bool,
    /// 0: no limit.
    pub max_discs: u32,
    pub max_failures: u32,
    /// 0: none; else the preset's position + 1.
    pub preset: usize,
    pub name: String,
    // The batch.
    pub phase: Phase,
    pub view: Option<BatchView>,
    pub result: Option<String>,
    pub queue_sel: Option<usize>,
    // The library check.
    pub choice: Choice,
    pub checking: bool,
    pub check_stopping: bool,
    pub check_fraction: Option<f64>,
    pub check_step: String,
    pub check_result: Option<Result<(bool, String, String), String>>,
    // The background service (None: not running).
    pub service: Option<Status>,
}

impl Library {
    pub fn new(root: Option<PathBuf>) -> Library {
        Library {
            root,
            max_failures: drivesalvage::archive::engine::DEFAULT_MAX_FAILURES,
            ..Library::default()
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Stopping)
    }

    /// A new library folder; returns whether to read it.
    pub fn set_root(&mut self, p: PathBuf) -> bool {
        if self.busy() || self.checking {
            return false;
        }
        self.root = Some(p);
        self.data = None;
        self.error = None;
        self.selected = None;
        self.report_sel = None;
        self.report = None;
        self.preset = 0;
        self.check_result = None;
        self.loading = true;
        true
    }

    /// Read the library again; returns its folder.
    pub fn reload(&mut self) -> Option<PathBuf> {
        let r = self.root.clone()?;
        self.loading = true;
        Some(r)
    }

    /// The library at `root` was read. Late answers are dropped.
    pub fn set_data(&mut self, root: &Path, r: Result<LibraryData, String>) -> bool {
        if self.root.as_deref() != Some(root) {
            return false;
        }
        self.loading = false;
        match r {
            Ok(d) => {
                let id = self.entry().map(|e| e.record.id.clone());
                self.error = None;
                if self.preset > d.presets.len() {
                    self.preset = 0;
                }
                self.data = Some(d);
                self.filter();
                self.selected = id
                    .and_then(|id| {
                        self.shown
                            .iter()
                            .position(|&i| self.entries()[i].record.id == id)
                    })
                    .or((!self.shown.is_empty()).then_some(0));
            }
            Err(e) => {
                self.error = Some(e);
                self.data = None;
                self.shown.clear();
                self.selected = None;
            }
        }
        true
    }

    fn entries(&self) -> &[Entry] {
        self.data.as_ref().map_or(&[], |d| &d.entries)
    }

    fn filter(&mut self) {
        self.shown = drivesalvage_appcore::library_view::search(self.entries(), &self.query);
    }

    pub fn set_query(&mut self, q: &str) {
        self.query = q.chars().take(200).collect();
        self.filter();
        self.selected = (!self.shown.is_empty()).then_some(0);
    }

    pub fn shown(&self) -> usize {
        self.shown.len()
    }

    pub fn current(&self) -> Option<usize> {
        self.selected
    }

    pub fn select(&mut self, i: usize) {
        if i < self.shown.len() {
            self.selected = Some(i);
        }
    }

    pub fn entry(&self) -> Option<&Entry> {
        self.entries().get(*self.shown.get(self.selected?)?)
    }

    /// The selected disc's folder (absolute).
    pub fn entry_folder(&self) -> Option<PathBuf> {
        Some(self.root.as_ref()?.join(&self.entry()?.folder))
    }

    fn check_of(&self, e: &Entry, now: Timestamp) -> drivesalvage_appcore::library_view::CheckLine {
        let c = self.data.as_ref().and_then(|d| d.checks.get(&e.record.id));
        check_line(c, now)
    }

    /// Catalogue row `i`: title, subtitle, meta, tone, badge, badge tone.
    pub fn row(
        &self,
        i: usize,
        now: Timestamp,
    ) -> Option<(String, String, String, Tone, String, Tone)> {
        let e = self.entries().get(*self.shown.get(i)?)?;
        let (tone, word) = state_look(e.record.state);
        let c = self.check_of(e, now);
        let (badge, bt) = if c.problem {
            ("ROT".to_owned(), Tone::Bad)
        } else {
            (word.to_owned(), tone)
        };
        Some((
            e.record
                .title
                .clone()
                .unwrap_or_else(|| e.record.label.clone()),
            disc_line(e),
            e.record.archived.chars().take(10).collect(),
            if c.problem { Tone::Bad } else { tone },
            badge,
            bt,
        ))
    }

    /// The selected disc's properties and its check line (text, tone).
    pub fn details(&self, now: Timestamp) -> (Vec<(String, String)>, String, Tone) {
        let Some(e) = self.entry() else {
            return (Vec::new(), String::new(), Tone::Neutral);
        };
        let r = &e.record;
        let mut v = vec![
            ("Label".to_owned(), r.label.clone()),
            ("Disc ID".to_owned(), r.id.clone()),
            (
                "Medium".to_owned(),
                r.profile.clone().unwrap_or_else(|| r.medium.to_uppercase()),
            ),
            ("Content".to_owned(), r.content.clone()),
            (
                "State".to_owned(),
                format!("{} · {}", r.state.describe(), r.verdict),
            ),
            ("Archived".to_owned(), r.archived.clone()),
            ("Reads".to_owned(), r.runs.to_string()),
            ("Folder".to_owned(), e.folder.clone()),
        ];
        if let Some(n) = r.notes.as_ref().filter(|n| !n.is_empty()) {
            v.push(("Notes".into(), n.clone()));
        }
        if let Some(c) = &r.copy_of {
            v.push(("Copy of".into(), c.clone()));
        }
        let c = self.check_of(e, now);
        let tone = if c.problem {
            Tone::Bad
        } else if c.due {
            Tone::Warn
        } else {
            Tone::Good
        };
        (v, c.text, tone)
    }

    /// The library's check summary.
    pub fn check_summary(&self, now: Timestamp) -> CheckSummary {
        match &self.data {
            Some(d) => CheckSummary::new(&d.entries, &d.checks, now),
            None => CheckSummary::default(),
        }
    }

    // The reports.

    pub fn reports(&self) -> &[(String, String, String)] {
        self.data.as_ref().map_or(&[], |d| &d.reports)
    }

    pub fn report_current(&self) -> Option<usize> {
        self.report_sel
    }

    /// Choose report `i`; returns its id to read.
    pub fn select_report(&mut self, i: usize) -> Option<String> {
        let id = self.reports().get(i)?.0.clone();
        self.report_sel = Some(i);
        self.report = None;
        self.report_loading = true;
        Some(id)
    }

    pub fn set_report(&mut self, id: &str, r: Result<ReportView, String>) {
        let want = self
            .report_sel
            .and_then(|i| self.reports().get(i))
            .map(|r| r.0.as_str());
        if want == Some(id) {
            self.report_loading = false;
            self.report = Some(r);
        }
    }

    // The drives and the batch.

    /// The optical drives the batch may use (all on by default).
    pub fn set_drives(&mut self, list: Vec<Device>) {
        let old: Vec<(PathBuf, bool)> = self
            .drives
            .iter()
            .zip(&self.use_drive)
            .map(|(d, u)| (d.node.clone(), *u))
            .collect();
        self.drives = list
            .into_iter()
            .filter(|d| d.kind == Kind::Optical)
            .take(32)
            .collect();
        self.use_drive = self
            .drives
            .iter()
            .map(|d| old.iter().find(|o| o.0 == d.node).is_none_or(|o| o.1))
            .collect();
    }

    pub fn toggle_drive(&mut self, i: usize, on: bool) {
        if let Some(u) = self.use_drive.get_mut(i) {
            *u = on;
        }
    }

    pub fn presets(&self) -> &[Preset] {
        self.data.as_ref().map_or(&[], |d| &d.presets)
    }

    /// The chosen preset's description.
    pub fn preset_text(&self) -> String {
        match self
            .preset
            .checked_sub(1)
            .and_then(|i| self.presets().get(i))
        {
            Some(p) => p
                .description
                .clone()
                .unwrap_or_else(|| format!("The preset {}", p.name)),
            None => "The app's settings: passes, time budget, drive state".into(),
        }
    }

    /// Why a batch cannot start, in plain words.
    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A batch is running".into());
        }
        if self.checking {
            return Some("A library check is running".into());
        }
        if self.root.is_none() {
            return Some("Choose the library folder".into());
        }
        if self.error.is_some() {
            return Some("The library cannot be read (see above)".into());
        }
        if self.data.is_none() {
            return Some("Reading the library…".into());
        }
        if self.drives.is_empty() {
            return Some("No optical drive found".into());
        }
        if !self.use_drive.iter().any(|u| *u) {
            return Some("Choose at least one drive".into());
        }
        if let Some(s) = &self.service {
            if s.batch.is_some() {
                return Some("The background service is running a batch".into());
            }
        }
        None
    }

    pub fn options(&self) -> Option<BatchOptions> {
        if self.blocker().is_some() {
            return None;
        }
        let drives: Vec<PathBuf> = self
            .drives
            .iter()
            .zip(&self.use_drive)
            .filter(|(_, u)| **u)
            .map(|(d, _)| d.node.clone())
            .collect();
        let mut o = BatchOptions::new(self.root.clone()?, drives);
        o.on_duplicate = DUPLICATES[self.duplicate.min(2)].1;
        o.protection = if self.refuse_protected {
            ProtectionPolicy::Skip
        } else {
            ProtectionPolicy::CopyAsIs
        };
        o.max_discs = (self.max_discs > 0).then_some(self.max_discs);
        o.max_failures = (self.max_failures > 0).then_some(self.max_failures);
        o.preset = self
            .preset
            .checked_sub(1)
            .and_then(|i| self.presets().get(i))
            .map(|p| p.name.clone());
        let name = self.name.trim();
        o.name = (!name.is_empty()).then(|| name.chars().take(100).collect());
        Some(o)
    }

    /// Start a batch: the options for the worker.
    pub fn start(&mut self) -> Option<BatchOptions> {
        let o = self.options()?;
        self.view = Some(BatchView::new(&o.drives));
        self.phase = Phase::Running;
        self.result = None;
        self.queue_sel = None;
        Some(o)
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Running {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    /// One event of the running batch.
    pub fn event(&mut self, drive: Option<usize>, e: &BatchEvent) -> Effect {
        let busy = self.busy();
        match self.view.as_mut() {
            Some(v) if busy => v.event(drive, e),
            _ => Effect::default(),
        }
    }

    pub fn finish(&mut self, r: Result<String, String>) {
        if !self.busy() {
            return;
        }
        match r {
            Ok(s) => {
                let v = self.view.as_ref();
                let trouble = v.is_some_and(|v| {
                    v.rows.iter().any(|r| {
                        matches!(
                            r.outcome,
                            Outcome::Failed | Outcome::NeedsAnotherPass | Outcome::DoneWithErrors
                        )
                    }) || v.cards.iter().any(|c| c.state == DriveState::Attention)
                });
                self.phase = if trouble {
                    Phase::Problems
                } else {
                    Phase::Done
                };
                self.result = Some(s);
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.result = Some(e);
            }
        }
    }

    pub fn queue(&self) -> &[QueueRow] {
        self.view.as_ref().map_or(&[], |v| &v.rows)
    }

    /// The line above the console and its tone.
    pub fn headline(&self) -> (String, Tone) {
        let totals = self
            .view
            .as_ref()
            .map(BatchView::totals)
            .unwrap_or_default();
        match self.phase {
            Phase::Running => (
                if totals.is_empty() {
                    "The batch is running: put a disc in a drive".into()
                } else {
                    format!("Running · {totals}")
                },
                Tone::Accent,
            ),
            Phase::Stopping => ("Stopping after the current step…".into(), Tone::Warn),
            Phase::Done | Phase::Problems => (
                format!(
                    "{}{}",
                    self.result.clone().unwrap_or_default(),
                    if totals.is_empty() {
                        String::new()
                    } else {
                        format!(" · {totals}")
                    }
                ),
                if self.phase == Phase::Done {
                    Tone::Good
                } else {
                    Tone::Warn
                },
            ),
            Phase::Failed => (
                format!(
                    "The batch stopped: {}",
                    self.result.as_deref().unwrap_or("unknown error")
                ),
                Tone::Bad,
            ),
            Phase::Idle => match &self.service {
                Some(s) if s.batch.is_some() => (
                    "The background service is running a batch (see its cards)".into(),
                    Tone::Accent,
                ),
                _ => match self.blocker() {
                    Some(b) => (b, Tone::Unknown),
                    None => (
                        "Ready: start a batch, then feed discs; each tray opens when its disc is done"
                            .into(),
                        Tone::Neutral,
                    ),
                },
            },
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        match self.phase {
            Phase::Idle => ("IDLE", Tone::Unknown),
            Phase::Running => ("RUNNING", Tone::Accent),
            Phase::Stopping => ("STOPPING", Tone::Warn),
            Phase::Done => ("DONE", Tone::Good),
            Phase::Problems => ("CHECK DISCS", Tone::Warn),
            Phase::Failed => ("FAILED", Tone::Bad),
        }
    }

    /// The service's line, when it runs.
    pub fn service_text(&self) -> Option<String> {
        let s = self.service.as_ref()?;
        let mut p = vec![format!(
            "The background service watches {} drive{}",
            s.drives.len(),
            if s.drives.len() == 1 { "" } else { "s" }
        )];
        if s.intake_paused {
            p.push("intake paused".into());
        }
        if let Some(b) = &s.batch {
            p.push(format!(
                "batch {}{}",
                b.batch.as_deref().unwrap_or(&b.job),
                if b.stopping { " (stopping)" } else { "" }
            ));
        }
        if s.queued > 0 {
            p.push(format!("{} queued", s.queued));
        }
        Some(p.join(" · "))
    }

    // The library check.

    /// Start a check; returns the library folder.
    pub fn start_check(&mut self) -> Option<PathBuf> {
        if self.checking || self.busy() || self.data.is_none() {
            return None;
        }
        self.checking = true;
        self.check_stopping = false;
        self.check_fraction = Some(0.0);
        self.check_step = "Starting".into();
        self.check_result = None;
        self.root.clone()
    }

    pub fn stop_check(&mut self) -> bool {
        if !self.checking || self.check_stopping {
            return false;
        }
        self.check_stopping = true;
        true
    }

    pub fn check_progress(&mut self, f: Option<f64>, step: &str) {
        if self.checking {
            self.check_fraction = f.map(|f| f.clamp(0.0, 1.0));
            self.check_step = step.chars().take(200).collect();
        }
    }

    pub fn finish_check(&mut self, r: Result<(bool, String, String), String>) {
        self.checking = false;
        self.check_stopping = false;
        self.check_fraction = None;
        self.check_result = Some(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::demo_library::{demo_batch_events, demo_library};

    fn device(n: &str) -> Device {
        Device {
            node: n.into(),
            vendor: "DSTEST".into(),
            model: "Virtual".into(),
            ..Device::default()
        }
    }

    #[test]
    fn catalogue_search_selection_and_late_answers() {
        let now: Timestamp = "2026-12-23T00:00:00Z".parse().unwrap();
        let mut l = Library::new(Some("/lib".into()));
        assert!(!l.set_data(Path::new("/other"), Ok(demo_library())));
        assert!(l.set_data(Path::new("/lib"), Ok(demo_library())));
        let n = l.shown();
        assert!(n >= 6, "{n}");
        assert_eq!(l.current(), Some(0));
        l.set_query("wedding");
        assert_eq!(l.shown(), 1);
        let (props, check, _) = l.details(now);
        assert!(props.iter().any(|p| p.1 == "WEDDING_2019"), "{props:?}");
        assert!(!check.is_empty());
        l.set_query("no such disc");
        assert_eq!(l.shown(), 0);
        assert!(l.entry().is_none());
        l.set_query("");
        assert_eq!(l.shown(), n);
        // A disc whose last check found changed files shows as rot.
        let rot = (0..n)
            .filter_map(|i| l.row(i, now))
            .filter(|r| r.4 == "ROT")
            .count();
        assert_eq!(rot, 1);
        let s = l.check_summary(now);
        assert_eq!(s.problems, 1);
        assert!(s.due > 0);
    }

    #[test]
    fn a_batch_on_two_drives() {
        let mut l = Library::new(None);
        assert_eq!(l.blocker().as_deref(), Some("Choose the library folder"));
        l.set_root("/lib".into());
        l.set_data(Path::new("/lib"), Ok(demo_library()));
        let mut disk = device("/dev/sdz");
        disk.kind = Kind::Disk;
        l.set_drives(vec![device("/dev/sr1"), disk, device("/dev/sr2")]);
        assert_eq!(l.drives.len(), 2);
        l.toggle_drive(0, false);
        l.toggle_drive(1, false);
        assert_eq!(l.blocker().as_deref(), Some("Choose at least one drive"));
        l.toggle_drive(0, true);
        l.toggle_drive(1, true);
        l.duplicate = 2;
        l.max_discs = 5;
        l.preset = 1;
        l.name = " Box 3 ".into();
        let o = l.start().unwrap();
        assert_eq!(o.drives.len(), 2);
        assert_eq!(o.on_duplicate, OnDuplicate::Copy);
        assert_eq!(o.max_discs, Some(5));
        assert_eq!(o.name.as_deref(), Some("Box 3"));
        assert!(o.preset.is_some());
        assert!(l.start().is_none());
        for (d, e) in demo_batch_events(&o.drives) {
            l.event(d, &e);
        }
        let v = l.view.as_ref().unwrap();
        assert!(v.multi());
        assert!(!l.queue().is_empty());
        assert!(l.headline().0.starts_with("Running"));
        l.finish(Ok("Batch ended: no new disc arrived".into()));
        assert_eq!(l.phase, Phase::Problems, "the demo batch has a failed disc");
        assert!(l.headline().0.contains("no new disc"));
        // The drives list keeps the choices across a refresh.
        l.toggle_drive(1, false);
        l.set_drives(vec![device("/dev/sr1"), device("/dev/sr2")]);
        assert_eq!(l.use_drive, [true, false]);
    }

    #[test]
    fn the_library_check_and_reports() {
        let mut l = Library::new(Some("/lib".into()));
        assert!(l.start_check().is_none(), "nothing read yet");
        l.set_data(Path::new("/lib"), Ok(demo_library()));
        assert_eq!(l.start_check().as_deref(), Some(Path::new("/lib")));
        assert!(l.start_check().is_none());
        assert!(l.blocker().is_some());
        l.check_progress(Some(1.5), "Checking WEDDING_2019");
        assert_eq!(l.check_fraction, Some(1.0));
        assert!(l.stop_check());
        assert!(!l.stop_check());
        l.finish_check(Err("Stopped".into()));
        assert!(!l.checking);
        let id = l.select_report(0).unwrap();
        l.set_report("someone-else", Err("x".into()));
        assert!(l.report.is_none());
        l.set_report(&id, Err("unreadable".into()));
        assert!(l.report.is_some());
    }
}
