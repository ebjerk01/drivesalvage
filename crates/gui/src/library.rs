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
use drivesalvage_archive::model::Kind as FileKind;
use drivesalvage_archive::preset::Preset;
use drivesalvage_archive::{Entry, State};
use jiff::Timestamp;

use crate::backup::Tone;
use crate::drives::{Device, Kind};
use crate::map::SectorMap;

/// What the page asks of the background service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCtl {
    /// Pause (true) or resume intake: no new disc is taken in.
    Intake(bool),
    /// Stop the service's running batch after its current step.
    StopBatch(String),
    /// Stop one drive of the service's batch; the others go on.
    StopDrive(PathBuf),
    /// Open a drive's tray.
    Eject(PathBuf),
}

/// A catalogue chore on a worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chore {
    /// Write the offline HTML catalogue into a new or empty folder.
    Export(PathBuf),
    /// Rebuild the catalogue from the disc folders.
    Rebuild,
}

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

/// The catalogue's kind filter.
pub const KINDS: [(&str, Option<FileKind>); 6] = [
    ("All files", None),
    ("Photos", Some(FileKind::Photo)),
    ("Videos", Some(FileKind::Video)),
    ("Audio", Some(FileKind::Audio)),
    ("Documents", Some(FileKind::Document)),
    ("Other files", Some(FileKind::Other)),
];

/// A batch outcome's tone and badge word.
pub fn outcome_look(o: Outcome) -> (Tone, &'static str) {
    match o {
        // The app's one vocabulary (src/status.rs) where a state applies.
        Outcome::Done => (Tone::Good, crate::status::Status::Complete.word()),
        Outcome::DoneWithErrors => (Tone::Warn, crate::status::Status::Damaged.word()),
        Outcome::NeedsAnotherPass => (Tone::Warn, "AGAIN"),
        Outcome::Failed => (Tone::Bad, crate::status::Status::Failed.word()),
        Outcome::Refused => (Tone::Warn, crate::status::Status::Blocked.word()),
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
    /// The kind filter: a position in [`KINDS`].
    pub kind: usize,
    shown: Vec<usize>,
    /// Per shown disc: how many of its files match, and the first names.
    matches: Vec<(usize, Vec<String>)>,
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
    /// A service request is under way.
    pub service_busy: bool,
    // Presets: the name to save the settings under.
    pub preset_name: String,
    pub preset_busy: bool,
    // The selected disc's title and notes.
    pub note_open: bool,
    pub note_title: String,
    pub note_text: String,
    pub note_busy: bool,
    // Export and rebuild.
    pub chore: Option<Chore>,
    pub chore_stopping: bool,
    /// The last chore's verdict (ok, text) and the exported page.
    pub chore_result: Option<(bool, String)>,
    pub exported: Option<PathBuf>,
    /// The batch reads only the discs that need another pass.
    pub retry: bool,
    /// The live sector map of a one-drive batch.
    pub map: Option<SectorMap>,
    /// A message for a toast, taken by the glue.
    pub notice: Option<(String, Tone)>,
    /// Choose this preset when the library is read again.
    pub want_preset: Option<String>,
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
                if let Some(n) = self.want_preset.take() {
                    if let Some(i) = d.presets.iter().position(|p| p.name == n) {
                        self.preset = i + 1;
                    }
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
        let words: Vec<String> = self.query.split_whitespace().map(str::to_owned).collect();
        let kind = KINDS.get(self.kind).and_then(|k| k.1);
        if words.is_empty() && kind.is_none() {
            let n = self.entries().len();
            self.shown = (0..n).collect();
            self.matches = vec![(0, Vec::new()); n];
            return;
        }
        let entries = self.entries();
        // The archive's search (every word in the disc or
        // its file names; with a kind, discs with such files).
        let mut v: Vec<(usize, (usize, Vec<String>))> =
            drivesalvage_archive::search::search(entries, &words, kind)
                .iter()
                .filter_map(|h| {
                    let i = entries.iter().position(|e| e.record.id == h.id)?;
                    let m = if !h.whole_disc || kind.is_some() {
                        (
                            h.files.len(),
                            h.files
                                .iter()
                                .take(4)
                                .map(|f| f.path.rsplit('/').next().unwrap_or(&f.path).to_owned())
                                .collect(),
                        )
                    } else {
                        (0, Vec::new())
                    };
                    Some((i, m))
                })
                .collect();
        v.sort_by_key(|x| x.0);
        v.dedup_by_key(|x| x.0);
        self.shown = v.iter().map(|x| x.0).collect();
        self.matches = v.into_iter().map(|x| x.1).collect();
    }

    /// Show only discs with files of kind `i` (a position in [`KINDS`]).
    pub fn set_kind(&mut self, i: usize) {
        if i < KINDS.len() && i != self.kind {
            self.kind = i;
            self.filter();
            self.selected = (!self.shown.is_empty()).then_some(0);
        }
    }

    /// The disc of catalogue row `i`.
    pub fn entry_at(&self, i: usize) -> Option<&Entry> {
        self.entries().get(*self.shown.get(i)?)
    }

    /// Every disc of the library.
    pub fn all_entries(&self) -> &[Entry] {
        self.entries()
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
        let sub = match self.matches.get(i) {
            Some((n, names)) if *n > 0 => format!(
                "{} matching file{}: {}{}",
                n,
                if *n == 1 { "" } else { "s" },
                names.join(", "),
                if *n > names.len() { ", …" } else { "" }
            ),
            _ => disc_line(e),
        };
        Some((
            e.record
                .title
                .clone()
                .unwrap_or_else(|| e.record.label.clone()),
            sub,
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
        if self.chore.is_some() {
            return Some("Wait for the catalogue work to end".into());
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
        self.retry = false;
        self.map = None;
        Some(o)
    }

    /// The discs on the "needs another pass" list.
    pub fn retry_count(&self) -> usize {
        self.entries()
            .iter()
            .filter(|e| e.record.state.needs_pass())
            .count()
    }

    /// Why the retry batch cannot start, or `None`.
    pub fn retry_blocker(&self) -> Option<String> {
        if let Some(b) = self.blocker() {
            return Some(b);
        }
        if self.retry_count() == 0 {
            return Some("No disc needs another pass".into());
        }
        None
    }

    /// A batch that reads only the discs needing another pass: they are
    /// read again where they failed, other discs are ejected unread.
    pub fn start_retry(&mut self) -> Option<BatchOptions> {
        if self.retry_blocker().is_some() {
            return None;
        }
        let mut o = self.start()?;
        o.retry = true;
        self.retry = true;
        Some(o)
    }

    /// Why the selected disc cannot be read again now, or `None`.
    pub fn read_again_blocker(&self) -> Option<String> {
        if let Some(b) = self.blocker() {
            return Some(b);
        }
        match self.entry() {
            Some(e) if e.record.state.needs_pass() => None,
            Some(_) => Some("This disc does not need another pass".into()),
            None => Some("Select a disc".into()),
        }
    }

    /// Read the selected disc again where it failed (Read again): a retry
    /// batch of that disc only; other discs are ejected unread.
    pub fn start_read_again(&mut self) -> Option<BatchOptions> {
        if self.read_again_blocker().is_some() {
            return None;
        }
        let id = self.entry()?.record.id.clone();
        let mut o = self.start()?;
        o.retry = true;
        o.only_disc = Some(id);
        self.retry = true;
        Some(o)
    }

    /// The live map of a one-drive batch.
    pub fn map_event(&mut self, e: crate::backend::pages_b::JobEvent) {
        use crate::backend::pages_b::JobEvent;
        if !self.busy() {
            return;
        }
        match e {
            JobEvent::MapReset(m) => self.map = Some(m),
            JobEvent::Map(v) => {
                if let Some(m) = self.map.as_mut() {
                    for (r, c) in v {
                        m.position = Some(r.end);
                        m.set(r, c);
                    }
                }
            }
            _ => {}
        }
    }

    // ---- presets

    /// Why the settings cannot be saved as a preset now, or `None`.
    pub fn preset_blocker(&self) -> Option<String> {
        if self.preset_busy {
            return Some("Saving…".into());
        }
        if self.root.is_none() || self.data.is_none() {
            return Some("Choose and read the library first".into());
        }
        let n = self.preset_name.trim();
        if n.is_empty() {
            return Some("Give the preset a name".into());
        }
        if n.chars().count() > 64 || n.contains(['/', '\\']) {
            return Some("A preset name is at most 64 characters, without / or \\".into());
        }
        None
    }

    /// The preset of that name exists (saving replaces it, after a question).
    pub fn preset_exists(&self) -> bool {
        let n = self.preset_name.trim();
        self.presets()
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(n))
    }

    /// Save the batch settings as a preset: (options, name, replace).
    pub fn start_save_preset(&mut self) -> Option<(BatchOptions, String, bool)> {
        if self.preset_blocker().is_some() {
            return None;
        }
        // The drives do not matter to a preset; any will do.
        let mut o = BatchOptions::new(self.root.clone()?, Vec::new());
        o.on_duplicate = DUPLICATES[self.duplicate.min(2)].1;
        o.protection = if self.refuse_protected {
            ProtectionPolicy::Skip
        } else {
            ProtectionPolicy::CopyAsIs
        };
        o.max_discs = (self.max_discs > 0).then_some(self.max_discs);
        o.max_failures = (self.max_failures > 0).then_some(self.max_failures);
        self.preset_busy = true;
        Some((o, self.preset_name.trim().to_owned(), self.preset_exists()))
    }

    /// The preset was saved (its name) or not. The glue reads the library
    /// again; the saved preset is chosen then.
    pub fn preset_saved(&mut self, r: Result<String, String>) {
        self.preset_busy = false;
        match r {
            Ok(name) => {
                self.notice = Some((format!("Preset “{name}” saved"), Tone::Good));
                self.preset_name.clear();
                self.want_preset = Some(name);
            }
            Err(e) => self.notice = Some((e, Tone::Bad)),
        }
    }

    /// The chosen preset, to delete: (library, name).
    pub fn delete_preset_question(&self) -> Option<(PathBuf, String)> {
        if self.preset_busy || self.busy() {
            return None;
        }
        let p = self
            .preset
            .checked_sub(1)
            .and_then(|i| self.presets().get(i))?;
        Some((self.root.clone()?, p.name.clone()))
    }

    pub fn start_delete_preset(&mut self) -> Option<(PathBuf, String)> {
        let q = self.delete_preset_question()?;
        self.preset_busy = true;
        Some(q)
    }

    pub fn preset_deleted(&mut self, r: Result<String, String>) {
        self.preset_busy = false;
        match r {
            Ok(name) => {
                self.preset = 0;
                self.notice = Some((format!("Preset “{name}” deleted"), Tone::Good));
            }
            Err(e) => self.notice = Some((e, Tone::Bad)),
        }
    }

    // ---- the selected disc's title and notes

    pub fn open_note(&mut self, open: bool) {
        if !open {
            self.note_open = false;
            return;
        }
        let Some((title, notes)) = self
            .entry()
            .map(|e| (e.record.title.clone(), e.record.notes.clone()))
        else {
            return;
        };
        self.note_title = title.unwrap_or_default();
        self.note_text = notes.unwrap_or_default();
        self.note_open = true;
    }

    /// Save the title and notes: (library, disc id, title, notes).
    pub fn start_save_note(&mut self) -> Option<(PathBuf, String, String, String)> {
        if self.note_busy || !self.note_open {
            return None;
        }
        let id = self.entry()?.record.id.clone();
        self.note_busy = true;
        Some((
            self.root.clone()?,
            id,
            self.note_title.clone(),
            self.note_text.clone(),
        ))
    }

    /// The disc's new entry, or why not.
    pub fn note_saved(&mut self, r: Result<Entry, String>) {
        self.note_busy = false;
        match r {
            Ok(e) => {
                if let Some(d) = self.data.as_mut() {
                    if let Some(old) = d.entries.iter_mut().find(|o| o.record.id == e.record.id) {
                        *old = e;
                    }
                }
                self.filter();
                self.note_open = false;
                self.notice = Some(("Title and notes saved".into(), Tone::Good));
            }
            Err(e) => self.notice = Some((e, Tone::Bad)),
        }
    }

    // ---- export and rebuild

    pub fn chore_blocker(&self) -> Option<String> {
        if self.chore.is_some() {
            return Some("Catalogue work is running".into());
        }
        if self.busy() || self.checking {
            return Some("Wait for the batch or the check to end".into());
        }
        match (&self.root, &self.data) {
            (None, _) => Some("Choose the library folder".into()),
            (Some(_), None) => Some("Reading the library…".into()),
            (Some(_), Some(d)) if d.entries.is_empty() => {
                Some("The library has no disc yet".into())
            }
            _ => None,
        }
    }

    /// Start a chore: the library folder.
    pub fn start_chore(&mut self, c: Chore) -> Option<PathBuf> {
        if self.chore_blocker().is_some() {
            return None;
        }
        self.chore = Some(c);
        self.chore_stopping = false;
        self.chore_result = None;
        self.root.clone()
    }

    pub fn stop_chore(&mut self) -> bool {
        if self.chore != Some(Chore::Rebuild) || self.chore_stopping {
            return false;
        }
        self.chore_stopping = true;
        true
    }

    /// The chore ended: its verdict, or why not.
    pub fn chore_done(&mut self, r: Result<String, String>) {
        let c = self.chore.take();
        self.chore_stopping = false;
        match (&c, &r) {
            (Some(Chore::Export(dir)), Ok(_)) => self.exported = Some(dir.join("index.html")),
            (Some(Chore::Export(_)), Err(_)) => self.exported = None,
            _ => {}
        }
        self.chore_result = Some(match r {
            Ok(t) => (true, t),
            Err(e) => (false, e),
        });
    }

    // ---- the background service

    /// The service runs and takes requests.
    pub fn service_on(&self) -> bool {
        self.service.is_some()
    }

    /// Why the batch cannot be handed to the service, or `None`.
    pub fn service_start_blocker(&self) -> Option<String> {
        if self.service.is_none() {
            return Some("The background service is not running".into());
        }
        self.blocker()
    }

    /// Hand the batch to the service (it runs without the app).
    pub fn start_in_service(&mut self) -> Option<BatchOptions> {
        if self.service_busy || self.service_start_blocker().is_some() {
            return None;
        }
        let o = self.options()?;
        self.service_busy = true;
        Some(o)
    }

    /// A control for the service, when it makes sense now.
    pub fn service_ctl(&mut self, c: ServiceCtl) -> Option<ServiceCtl> {
        let s = self.service.as_ref()?;
        if self.service_busy {
            return None;
        }
        let ok = match &c {
            ServiceCtl::Intake(p) => s.intake_paused != *p,
            ServiceCtl::StopBatch(_) => s.batch.as_ref().is_some_and(|b| !b.stopping),
            ServiceCtl::StopDrive(d) => s.batch.as_ref().is_some_and(|b| b.drives.contains(d)),
            ServiceCtl::Eject(d) => {
                s.drives.contains(d) && !s.batch.as_ref().is_some_and(|b| b.drives.contains(d))
            }
        };
        if !ok {
            return None;
        }
        self.service_busy = true;
        Some(c)
    }

    /// The service answered (a line for a toast) or not.
    pub fn service_done(&mut self, r: Result<String, String>) {
        self.service_busy = false;
        self.notice = Some(match r {
            Ok(t) => (t, Tone::Good),
            Err(e) => (e, Tone::Bad),
        });
    }

    /// The service's drives with what each does: (path, card line, busy in
    /// its batch).
    pub fn service_drives(&self) -> Vec<(PathBuf, String, bool)> {
        let Some(s) = &self.service else {
            return Vec::new();
        };
        s.drives
            .iter()
            .map(|d| {
                let line = s
                    .cards
                    .iter()
                    .find(|c| &c.path == d)
                    .map(|c| format!("{} · {}", c.title(), c.status()))
                    .unwrap_or_else(|| "idle".into());
                let busy = s.batch.as_ref().is_some_and(|b| b.drives.contains(d));
                (d.clone(), line, busy)
            })
            .collect()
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
                match (totals.is_empty(), self.retry) {
                    (true, false) => "The batch is running: put a disc in a drive".into(),
                    (true, true) => "Retry batch: put in a disc that needs another pass; other discs are ejected unread".into(),
                    (false, false) => format!("Running · {totals}"),
                    (false, true) => format!("Retry batch · {totals}"),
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

    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            // The background service runs a batch: the line below says so.
            Phase::Idle if self.service.as_ref().is_some_and(|s| s.batch.is_some()) => {
                Status::Working
            }
            Phase::Idle => Status::idle(false, self.blocker().is_none()),
            Phase::Running => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Problems => Status::Damaged,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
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
    use crate::map::Cell;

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
    fn presets_notes_chores_retry_and_service() {
        use crate::backend::demo_library::{demo_batch_map, demo_service};
        let mut l = Library::new(Some("/lib".into()));
        l.set_data(Path::new("/lib"), Ok(demo_library()));
        l.set_drives(vec![device("/dev/sr1")]);
        // Presets: a name first; an existing name is replaced after a question.
        assert!(l.preset_blocker().unwrap().contains("name"));
        l.preset_name = "Quick".into();
        assert!(l.preset_blocker().is_none());
        let existing = l.presets()[0].name.clone();
        l.preset_name = existing.to_uppercase();
        assert!(l.preset_exists());
        l.preset_name = "Box set".into();
        let (o, name, replace) = l.start_save_preset().unwrap();
        assert_eq!((name.as_str(), replace), ("Box set", false));
        assert_eq!(o.library, PathBuf::from("/lib"));
        assert!(l.start_save_preset().is_none(), "busy");
        l.preset_saved(Ok("Box set".into()));
        assert!(l.notice.take().unwrap().0.contains("saved"));
        let mut d = demo_library();
        d.presets.push(drivesalvage_archive::preset::Preset {
            name: "Box set".into(),
            ..d.presets[0].clone()
        });
        let n = d.presets.len();
        l.set_data(Path::new("/lib"), Ok(d));
        assert_eq!(l.preset, n, "the saved preset is chosen");
        let (_, del) = l.start_delete_preset().unwrap();
        assert_eq!(del, "Box set");
        l.preset_deleted(Ok(del));
        assert_eq!(l.preset, 0);
        // Notes.
        l.select(0);
        l.open_note(true);
        assert_eq!(l.note_title, "Wedding, June 2019");
        l.note_text = "Box 3, top shelf".into();
        let (_, id, title, notes) = l.start_save_note().unwrap();
        assert_eq!(
            (id.as_str(), title.as_str(), notes.as_str()),
            ("d0001", "Wedding, June 2019", "Box 3, top shelf")
        );
        let mut e = l.entry().unwrap().clone();
        e.record.notes = Some(notes);
        l.note_saved(Ok(e));
        assert!(!l.note_open);
        assert_eq!(
            l.entry().unwrap().record.notes.as_deref(),
            Some("Box 3, top shelf")
        );
        // Export and rebuild: one at a time, and no batch meanwhile.
        assert!(l.start_chore(Chore::Export("/out".into())).is_some());
        assert!(l.start_chore(Chore::Rebuild).is_none());
        assert!(l.blocker().unwrap().contains("catalogue"));
        l.chore_done(Ok("8 discs".into()));
        assert_eq!(l.exported, Some(PathBuf::from("/out/index.html")));
        l.start_chore(Chore::Rebuild).unwrap();
        assert!(l.stop_chore());
        l.chore_done(Err("stopped".into()));
        assert!(!l.chore_result.as_ref().unwrap().0);
        // Retry: only the discs that need another pass.
        assert!(l.retry_count() > 0);
        let o = l.start_retry().unwrap();
        assert!(o.retry);
        assert!(l.headline().0.starts_with("Retry batch"));
        // The live map of a one-drive batch.
        for e in demo_batch_map() {
            l.map_event(e);
        }
        let m = l.map.as_ref().unwrap();
        assert!(m.counts()[Cell::Bad.index()] > 0);
        l.finish(Ok("done".into()));
        // The service: controls that make sense now only.
        assert!(
            l.service_ctl(ServiceCtl::Intake(true)).is_none(),
            "no service"
        );
        l.service = Some(demo_service());
        // While idle, the console's chip agrees with its line: the service
        // runs a batch.
        let was = std::mem::replace(&mut l.phase, Phase::Idle);
        assert_eq!(l.word().0, "WORKING");
        assert!(l.headline().0.contains("background service"));
        l.phase = was;
        assert!(
            l.service_ctl(ServiceCtl::Intake(false)).is_none(),
            "already on"
        );
        assert_eq!(
            l.service_ctl(ServiceCtl::Intake(true)),
            Some(ServiceCtl::Intake(true))
        );
        assert!(
            l.service_ctl(ServiceCtl::Eject("/dev/sr2".into()))
                .is_none(),
            "busy"
        );
        l.service_done(Ok("Intake paused".into()));
        assert!(
            l.service_ctl(ServiceCtl::Eject("/dev/sr1".into()))
                .is_none(),
            "in its batch"
        );
        assert!(l
            .service_ctl(ServiceCtl::Eject("/dev/sr2".into()))
            .is_some());
        l.service_done(Ok("ok".into()));
        assert!(l
            .service_ctl(ServiceCtl::StopDrive("/dev/sr1".into()))
            .is_some());
        l.service_done(Ok("ok".into()));
        assert!(l
            .service_start_blocker()
            .unwrap()
            .contains("service is running a batch"));
        let drives = l.service_drives();
        assert_eq!(drives.len(), 2);
        assert!(drives[0].2 && !drives[1].2);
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
