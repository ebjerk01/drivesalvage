// SPDX-License-Identifier: GPL-3.0-or-later
//! The File backup page's state machine, free of any toolkit: the saved
//! backup jobs with their health, the selected job's details and schedule,
//! Run now, its repository's snapshots, a restore into a new or empty
//! folder, a check (quick or full, with repair) and retention (a dry run
//! first, then the prune after a confirmation). A new job can be saved
//! from the page. Schedules (systemd user timers) are off until the user
//! switches one on.
//!
//! Provenance: original code over appcore's `filebackup`; the feature set
//! follows docs/FBACKUP.md.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use drivesalvage_appcore::filebackup::{
    self as fb, Deleted, JobForm, JobRow, NewJob, Policy, Pruned, Ran, Restored, SnapEntry,
    SnapshotRow, Verified,
};
use drivesalvage_appcore::human::bytes as human_bytes;

use crate::backend::pages_c::JobEvent;
use crate::backup::Tone;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Working,
    Stopping,
    Done,
    Problems,
    Stopped,
    Failed,
}

/// What the page runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Run,
    Restore,
    Check,
    DryRun,
    Prune,
}

/// A job for the engine.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Run {
        job: String,
    },
    Restore {
        repo: PathBuf,
        snapshot: String,
        /// Paths inside the snapshot (empty: all of it).
        paths: Vec<String>,
        target: PathBuf,
    },
    Check {
        repo: PathBuf,
        full: bool,
        repair: bool,
    },
    Prune {
        repo: PathBuf,
        job: String,
        policy: Policy,
        dry_run: bool,
    },
}

/// What a finished job brought back.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Ran(Ran),
    Restored(Restored),
    Checked(Verified),
    Pruned(Pruned),
}

/// The retention rules a page can set: (title, field).
pub const KEEP: [&str; 5] = ["Last", "Daily", "Weekly", "Monthly", "Yearly"];

/// Retention when the job has none: a week of days, a month of weeks, a
/// year of months.
pub fn default_policy() -> Policy {
    Policy {
        daily: 7,
        weekly: 4,
        monthly: 12,
        ..Policy::default()
    }
}

/// A health word in colour: (badge, tone).
pub fn health_badge(h: &str) -> (&'static str, Tone) {
    match h {
        "ok" => ("OK", Tone::Good),
        "partial" => ("PARTIAL", Tone::Warn),
        "failed" => ("FAILED", Tone::Bad),
        "missed" => ("MISSED", Tone::Warn),
        "running" => ("RUNNING", Tone::Accent),
        "stopped" => ("STOPPED", Tone::Unknown),
        _ => ("NEVER RUN", Tone::Unknown),
    }
}

/// The job form saves a new job or an edited one.
#[derive(Debug, Clone, PartialEq)]
pub enum Save {
    New(NewJob),
    Edit(JobForm),
}

/// The snapshot browser: one folder of one snapshot.
#[derive(Debug, Clone, Default)]
pub struct Browser {
    /// The snapshot's full id and short id.
    pub id: String,
    pub short: String,
    /// The folder shown ("" is the top).
    pub path: String,
    pub entries: Vec<SnapEntry>,
    pub loading: bool,
    pub error: Option<String>,
    /// The chosen entry, if any (else the folder shown is restored).
    pub current: Option<usize>,
}

impl Browser {
    /// What a restore from the browser takes: the chosen entry, else the
    /// folder shown, else (at the top) the whole snapshot.
    pub fn restore_paths(&self) -> Vec<String> {
        match self.current.and_then(|i| self.entries.get(i)) {
            Some(e) => vec![e.path.clone()],
            None if !self.path.is_empty() => vec![self.path.clone()],
            None => Vec::new(),
        }
    }
}

/// The parent of a path inside a snapshot ("" for the top).
pub fn parent_path(p: &str) -> String {
    p.trim_matches('/')
        .rsplit_once('/')
        .map(|(a, _)| a.to_owned())
        .unwrap_or_default()
}

/// A browser listing to read: (repo, snapshot id, folder).
pub type Listing = (PathBuf, String, String);

#[derive(Debug, Clone, Default)]
pub struct Fbackup {
    pub loaded: bool,
    pub loading: bool,
    pub jobs: Vec<JobRow>,
    pub current: usize,
    /// 0 snapshots and restore, 1 check, 2 retention.
    pub tab: usize,
    // The selected job's snapshots.
    pub snaps: Vec<SnapshotRow>,
    /// The job they belong to (`None`: to be read).
    pub snaps_of: Option<String>,
    pub snaps_loading: bool,
    pub snaps_problems: Vec<String>,
    pub snaps_error: Option<String>,
    pub snap_current: usize,
    /// The selected snapshot's browser, when open.
    pub browser: Option<Browser>,
    // Restore.
    pub target: Option<PathBuf>,
    /// Why the chosen folder cannot take a restore (not empty, a file).
    pub target_problem: Option<String>,
    // Check.
    pub full: bool,
    pub repair: bool,
    // Retention.
    pub policy: Policy,
    /// The job the policy was taken from.
    pub policy_of: Option<String>,
    /// The last dry run: its job, policy and decisions.
    pub plan: Option<(String, Policy, Pruned)>,
    // The job.
    pub phase: Phase,
    pub op: Option<Op>,
    pub fraction: Option<f64>,
    pub progress: String,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    // The schedule switch.
    pub schedule_busy: bool,
    pub schedule_error: Option<String>,
    // A new job.
    pub new_open: bool,
    pub new: NewJob,
    pub new_busy: bool,
    pub new_error: Option<String>,
    /// The form edits this saved job (its name stays), not a new one.
    pub editing: Option<String>,
    /// The exclude patterns, comma-separated.
    pub new_exclude: String,
    // Keep rules and delete.
    pub keep_busy: bool,
    pub delete_busy: bool,
    /// The last thing a job change did ("Job 'x' deleted…"), for a toast.
    pub notice: Option<(String, Tone)>,
}

impl Fbackup {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    pub fn selected(&self) -> Option<&JobRow> {
        self.jobs.get(self.current)
    }

    /// A new job list; the selected job stays selected.
    pub fn set_jobs(&mut self, rows: Vec<JobRow>) {
        let name = self.selected().map(|j| j.name.clone());
        self.jobs = rows;
        self.loaded = true;
        self.loading = false;
        self.current = name
            .and_then(|n| self.jobs.iter().position(|j| j.name == n))
            .unwrap_or(0);
        self.job_changed();
    }

    fn job_changed(&mut self) {
        let name = self.selected().map(|j| j.name.clone());
        if self.snaps_of.is_some() && self.snaps_of != name {
            self.snaps.clear();
            self.snaps_of = None;
            self.snaps_problems.clear();
            self.snaps_error = None;
            self.snap_current = 0;
            self.browser = None;
        }
        if self.policy_of != name {
            self.policy = self
                .selected()
                .and_then(|j| j.keep)
                .filter(|p| !p.is_empty())
                .unwrap_or_else(default_policy);
            self.policy_of = name;
            self.plan = None;
        }
        self.schedule_error = None;
    }

    /// Select job `i`.
    pub fn select(&mut self, i: usize) {
        if i < self.jobs.len() && i != self.current {
            self.current = i;
            self.job_changed();
        }
    }

    /// The snapshots to read now, if they are not read yet: (repo, job).
    pub fn want_snapshots(&mut self) -> Option<(PathBuf, String)> {
        let j = self.selected()?;
        if self.snaps_loading || self.snaps_of.as_deref() == Some(j.name.as_str()) {
            return None;
        }
        let w = (PathBuf::from(&j.repo), j.name.clone());
        self.snaps_loading = true;
        Some(w)
    }

    /// The snapshots of `job` were read.
    pub fn set_snapshots(&mut self, job: &str, r: Result<(Vec<SnapshotRow>, Vec<String>), String>) {
        self.snaps_loading = false;
        if self.selected().map(|j| j.name.as_str()) != Some(job) {
            return;
        }
        self.snaps_of = Some(job.to_owned());
        self.snap_current = 0;
        self.browser = None;
        match r {
            Ok((s, p)) => {
                self.snaps = s;
                self.snaps_problems = p;
                self.snaps_error = None;
            }
            Err(e) => {
                self.snaps.clear();
                self.snaps_problems.clear();
                self.snaps_error = Some(e);
            }
        }
    }

    pub fn select_snapshot(&mut self, i: usize) {
        if i < self.snaps.len() && i != self.snap_current {
            self.snap_current = i;
            self.browser = None;
        }
    }

    // ---- the snapshot browser

    /// Open the selected snapshot's browser at its top: the listing to read.
    pub fn open_browser(&mut self) -> Option<Listing> {
        let s = self.snapshot()?;
        self.browser = Some(Browser {
            id: s.id.clone(),
            short: s.short_id.clone(),
            ..Browser::default()
        });
        self.browse_to(String::new())
    }

    pub fn close_browser(&mut self) {
        self.browser = None;
    }

    /// Show folder `path` of the open snapshot: the listing to read.
    pub fn browse_to(&mut self, path: String) -> Option<Listing> {
        let repo = PathBuf::from(&self.selected()?.repo);
        let b = self.browser.as_mut()?;
        if b.loading {
            return None;
        }
        b.loading = true;
        b.error = None;
        Some((repo, b.id.clone(), path))
    }

    /// Open entry `i` when it is a folder.
    pub fn enter(&mut self, i: usize) -> Option<Listing> {
        let p = {
            let e = self.browser.as_ref()?.entries.get(i)?;
            if !e.dir {
                return None;
            }
            e.path.clone()
        };
        self.browse_to(p)
    }

    /// One folder up (nothing at the top).
    pub fn up(&mut self) -> Option<Listing> {
        let b = self.browser.as_ref()?;
        if b.path.is_empty() {
            return None;
        }
        let p = parent_path(&b.path);
        self.browse_to(p)
    }

    /// Folder `path` of snapshot `id` was read.
    pub fn set_listing(&mut self, id: &str, path: &str, r: Result<Vec<SnapEntry>, String>) {
        let Some(b) = self.browser.as_mut().filter(|b| b.id == id) else {
            return;
        };
        b.loading = false;
        match r {
            Ok(v) => {
                b.path = path.trim_matches('/').to_owned();
                b.entries = v;
                b.current = None;
                b.error = None;
            }
            Err(e) => b.error = Some(e),
        }
    }

    /// Choose entry `i` of the browser (to restore it alone).
    pub fn select_entry(&mut self, i: usize) {
        if let Some(b) = self.browser.as_mut() {
            if i < b.entries.len() {
                b.current = Some(i);
            }
        }
    }

    /// What Restore restores now, in words: "the whole snapshot",
    /// "'Photos/2024'".
    pub fn restore_what(&self) -> String {
        match &self.browser {
            Some(b) => match b.restore_paths().first() {
                Some(p) => format!("'{p}'"),
                None => "the whole snapshot".into(),
            },
            None => "the whole snapshot".into(),
        }
    }

    /// The browser's rows: (title, subtitle, meta, tone, badge).
    pub fn entry_row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let e = self.browser.as_ref()?.entries.get(i)?;
        let (badge, tone) = if e.unreadable_bytes > 0 || e.error.is_some() {
            ("DAMAGED", Tone::Warn)
        } else if e.dir {
            ("FOLDER", Tone::Neutral)
        } else {
            ("", Tone::Neutral)
        };
        let mut sub = if e.dir {
            "folder · Return opens it".to_owned()
        } else if e.kind == "file" {
            human_bytes(e.size)
        } else {
            e.kind.to_owned()
        };
        if e.unreadable_bytes > 0 {
            sub.push_str(&format!(
                " · {} could not be read when it was backed up",
                human_bytes(e.unreadable_bytes)
            ));
        }
        if let Some(err) = &e.error {
            sub.push_str(&format!(" · {err}"));
        }
        let meta = e.mtime.get(..10).unwrap_or(&e.mtime).to_owned();
        Some((e.name.clone(), sub, meta, tone, badge.into()))
    }

    pub fn snapshot(&self) -> Option<&SnapshotRow> {
        self.snaps.get(self.snap_current)
    }

    /// The restore's folder and why it cannot be used (`None`: it can).
    pub fn set_target(&mut self, p: PathBuf, problem: Option<String>) {
        if self.busy() {
            return;
        }
        self.target = Some(p);
        self.target_problem = problem;
    }

    /// Retention rule `i` of [`KEEP`].
    pub fn keep(&self, i: usize) -> u32 {
        let p = &self.policy;
        [p.last, p.daily, p.weekly, p.monthly, p.yearly]
            .get(i)
            .copied()
            .unwrap_or(0)
    }

    pub fn set_keep(&mut self, i: usize, v: u32) {
        let v = v.min(999);
        let p = &mut self.policy;
        match i {
            0 => p.last = v,
            1 => p.daily = v,
            2 => p.weekly = v,
            3 => p.monthly = v,
            4 => p.yearly = v,
            _ => {}
        }
    }

    /// The dry run that the prune would carry out, if it is still current.
    pub fn current_plan(&self) -> Option<&Pruned> {
        let (job, policy, p) = self.plan.as_ref()?;
        (Some(job.as_str()) == self.selected().map(|j| j.name.as_str()) && *policy == self.policy)
            .then_some(p)
    }

    /// Why `op` cannot start now, or `None`.
    pub fn blocker(&self, op: Op) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        let Some(j) = self.selected() else {
            return Some(if self.loaded {
                "Save a backup job first".into()
            } else {
                "Reading the backup jobs…".into()
            });
        };
        match op {
            Op::Run if j.health == "running" => Some(format!(
                "Backup '{}' is running already (started by its schedule)",
                j.name
            )),
            Op::Run | Op::Check => None,
            Op::Restore => {
                if self.snapshot().is_none() {
                    Some(if self.snaps_loading {
                        "Reading the snapshots…".into()
                    } else {
                        "Choose a snapshot to restore".into()
                    })
                } else if self.target.is_none() {
                    Some("Choose a new or empty folder to restore into".into())
                } else {
                    self.target_problem.clone()
                }
            }
            Op::DryRun | Op::Prune if self.policy.is_empty() => {
                Some("Keep at least one snapshot: set a rule above 0".into())
            }
            Op::DryRun => None,
            Op::Prune if self.current_plan().is_none() => {
                Some("Run the dry run first, to see what would be removed".into())
            }
            Op::Prune if self.current_plan().is_some_and(|p| p.removed == 0) => {
                Some("The dry run removes nothing: no prune is needed".into())
            }
            Op::Prune => None,
        }
    }

    /// Start `op`: the request for the engine, or `None` (see [`blocker`]).
    ///
    /// [`blocker`]: Fbackup::blocker
    pub fn start(&mut self, op: Op) -> Option<Request> {
        if self.blocker(op).is_some() {
            return None;
        }
        let j = self.selected()?.clone();
        let repo = PathBuf::from(&j.repo);
        let r = match op {
            Op::Run => Request::Run { job: j.name },
            Op::Restore => Request::Restore {
                repo,
                snapshot: self.snapshot()?.id.clone(),
                paths: self
                    .browser
                    .as_ref()
                    .map(Browser::restore_paths)
                    .unwrap_or_default(),
                target: self.target.clone()?,
            },
            Op::Check => Request::Check {
                repo,
                full: self.full,
                repair: self.repair,
            },
            Op::DryRun | Op::Prune => Request::Prune {
                repo,
                job: j.name,
                policy: self.policy,
                dry_run: op == Op::DryRun,
            },
        };
        self.phase = Phase::Working;
        self.op = Some(op);
        self.fraction = None;
        self.progress = match op {
            Op::Run => "Starting the backup…",
            Op::Restore => "Opening the snapshot…",
            Op::Check => "Opening the repository…",
            Op::DryRun => "Working out what would be removed…",
            Op::Prune => "Removing snapshots…",
        }
        .into();
        self.outcome = None;
        self.error = None;
        Some(r)
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn event(&mut self, e: JobEvent) {
        match e {
            JobEvent::Fraction(f, s) => {
                self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                if !s.is_empty() {
                    self.progress = s;
                }
            }
            JobEvent::Step(s) => self.progress = s,
            _ => {}
        }
    }

    /// The job ended. Returns whether the job list should be read again
    /// (a run changes its job's health).
    pub fn finish(&mut self, r: Result<Outcome, String>) -> bool {
        let stopping = self.phase == Phase::Stopping;
        let op = self.op;
        self.fraction = None;
        match r {
            Ok(o) => {
                self.phase = match &o {
                    Outcome::Ran(r) => match r.result.as_str() {
                        "ok" => Phase::Done,
                        "partial" => Phase::Problems,
                        "stopped" => Phase::Stopped,
                        _ => {
                            self.error = Some(r.verdict.clone());
                            Phase::Failed
                        }
                    },
                    Outcome::Restored(r) if r.damaged.is_empty() => Phase::Done,
                    Outcome::Restored(_) => Phase::Problems,
                    Outcome::Checked(v) if v.problems.iter().all(|p| p.3) => Phase::Done,
                    Outcome::Checked(_) => Phase::Problems,
                    Outcome::Pruned(p) if p.warnings.is_empty() => Phase::Done,
                    Outcome::Pruned(_) => Phase::Problems,
                };
                match &o {
                    Outcome::Pruned(p) if p.dry_run => {
                        if let Some(j) = self.selected() {
                            self.plan = Some((j.name.clone(), self.policy, p.clone()));
                        }
                    }
                    Outcome::Pruned(_) => {
                        self.plan = None;
                        self.snaps_of = None;
                    }
                    Outcome::Ran(_) => self.snaps_of = None,
                    // The next restore needs a new folder.
                    Outcome::Restored(_) => {
                        self.target = None;
                        self.target_problem = None;
                    }
                    Outcome::Checked(_) => {}
                }
                self.outcome = Some(o);
            }
            Err(e) => {
                self.phase = if stopping && e.contains("stopped") {
                    Phase::Stopped
                } else {
                    Phase::Failed
                };
                self.error = Some(e);
            }
        }
        op == Some(Op::Run)
    }

    /// Switch the selected job's schedule: (job, on).
    pub fn start_schedule(&mut self, on: bool) -> Option<(String, bool)> {
        if self.schedule_busy {
            return None;
        }
        let j = self.selected()?;
        if j.schedule_on == on {
            return None;
        }
        let w = (j.name.clone(), on);
        self.schedule_busy = true;
        self.schedule_error = None;
        Some(w)
    }

    /// The schedule was switched (with the job's new row), or not.
    pub fn schedule_done(&mut self, job: &str, r: Result<Option<JobRow>, String>) {
        self.schedule_busy = false;
        match r {
            Ok(Some(row)) => {
                if let Some(j) = self.jobs.iter_mut().find(|j| j.name == job) {
                    *j = row;
                }
            }
            Ok(None) => {}
            Err(e) => self.schedule_error = Some(e),
        }
    }

    // ---- a new job

    pub fn open_new(&mut self, open: bool) {
        self.new_open = open;
        self.new_error = None;
        if !open || self.editing.is_some() {
            self.new = NewJob::default();
            self.new_exclude.clear();
            self.editing = None;
        }
    }

    /// Edit the selected job in the form (its name stays).
    pub fn open_edit(&mut self) -> bool {
        if self.busy() || self.new_busy {
            return false;
        }
        let Some(j) = self.selected().cloned() else {
            return false;
        };
        self.new = NewJob {
            name: j.name.clone(),
            repo: PathBuf::from(&j.repo),
            paths: j.sources.iter().map(PathBuf::from).collect(),
            exclude: j.exclude.clone(),
        };
        self.new_exclude = j.exclude.join(", ");
        self.editing = Some(j.name.clone());
        self.new_open = true;
        self.new_error = None;
        true
    }

    pub fn set_new_exclude(&mut self, s: &str) {
        self.new_exclude = s.to_owned();
        self.new.exclude = s
            .split([',', '\n'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect();
        self.new_error = None;
    }

    pub fn set_new_name(&mut self, s: &str) {
        self.new.name = s.to_owned();
        self.new_error = None;
    }

    pub fn set_new_repo(&mut self, p: PathBuf) {
        self.new.repo = p;
        self.new_error = None;
    }

    pub fn add_new_paths(&mut self, v: Vec<PathBuf>) {
        for p in v {
            if !self.new.paths.contains(&p) {
                self.new.paths.push(p);
            }
        }
        self.new_error = None;
    }

    pub fn clear_new_paths(&mut self) {
        self.new.paths.clear();
    }

    /// Remove folder `i` from the form.
    pub fn remove_new_path(&mut self, i: usize) {
        if i < self.new.paths.len() {
            self.new.paths.remove(i);
        }
    }

    /// Why the new job cannot be saved yet.
    pub fn new_blocker(&self) -> Option<String> {
        if self.new_busy {
            return Some("Saving…".into());
        }
        if let Some(name) = &self.editing {
            if !self.jobs.iter().any(|j| &j.name == name) {
                return Some(format!("The job '{name}' is not saved any more"));
            }
            if self.busy() && self.selected().map(|j| &j.name) == Some(name) {
                return Some("Wait for the job's work to end".into());
            }
            return fb::new_job_problem(&self.new);
        }
        if self.jobs.iter().any(|j| j.name == self.new.name.trim()) {
            return Some(format!("There is a job '{}' already", self.new.name.trim()));
        }
        fb::new_job_problem(&self.new)
    }

    pub fn start_add(&mut self) -> Option<Save> {
        if self.new_blocker().is_some() {
            return None;
        }
        self.new_busy = true;
        self.new_error = None;
        Some(match &self.editing {
            Some(name) => Save::Edit(JobForm {
                name: name.clone(),
                repo: self.new.repo.clone(),
                paths: self.new.paths.clone(),
                exclude: self.new.exclude.clone(),
                keep: self
                    .jobs
                    .iter()
                    .find(|j| &j.name == name)
                    .and_then(|j| j.keep),
            }),
            None => Save::New(self.new.clone()),
        })
    }

    /// The new job was saved (its row) or not.
    pub fn added(&mut self, r: Result<JobRow, String>) {
        self.new_busy = false;
        match r {
            Ok(row) => {
                let name = row.name.clone();
                if let Some(j) = self.jobs.iter_mut().find(|j| j.name == name) {
                    // An edit: the new repository has its own snapshots.
                    let repo_changed = j.repo != row.repo;
                    *j = row;
                    if repo_changed && self.selected().map(|j| &j.name) == Some(&name) {
                        self.job_changed_snapshots();
                    }
                    self.notice = Some((format!("Job '{name}' saved"), Tone::Good));
                } else {
                    self.jobs.push(row);
                    self.jobs.sort_by(|a, b| a.name.cmp(&b.name));
                }
                if let Some(i) = self.jobs.iter().position(|j| j.name == name) {
                    self.current = i;
                    self.job_changed();
                }
                self.open_new(false);
            }
            Err(e) => self.new_error = Some(e),
        }
    }

    fn job_changed_snapshots(&mut self) {
        self.snaps.clear();
        self.snaps_of = None;
        self.snaps_problems.clear();
        self.snaps_error = None;
        self.snap_current = 0;
        self.browser = None;
    }

    // ---- keep rules stored with the job

    /// The rules on the page differ from the job's stored ones.
    pub fn keep_changed(&self) -> bool {
        let stored = self
            .selected()
            .and_then(|j| j.keep)
            .filter(|p| !p.is_empty());
        stored != Some(self.policy).filter(|p| !p.is_empty())
    }

    /// Why the rules cannot be stored with the job now, or `None`.
    pub fn keep_blocker(&self) -> Option<String> {
        if self.keep_busy {
            return Some("Saving…".into());
        }
        if self.selected().is_none() {
            return Some("Choose a job".into());
        }
        if !self.keep_changed() {
            return Some("These are the job's rules already".into());
        }
        None
    }

    /// Store the rules shown with the selected job: (job, policy).
    pub fn start_save_keep(&mut self) -> Option<(String, Option<Policy>)> {
        if self.keep_blocker().is_some() {
            return None;
        }
        self.keep_busy = true;
        let p = Some(self.policy).filter(|p| !p.is_empty());
        Some((self.selected()?.name.clone(), p))
    }

    /// The rules were stored (the job's new row) or not.
    pub fn keep_saved(&mut self, job: &str, r: Result<JobRow, String>) {
        self.keep_busy = false;
        match r {
            Ok(row) => {
                if let Some(j) = self.jobs.iter_mut().find(|j| j.name == job) {
                    *j = row;
                }
                self.notice = Some((
                    format!(
                        "Job '{job}' keeps {} from now on, applied after each run",
                        self.selected()
                            .and_then(|j| j.keep)
                            .map(|p| fb::policy_words(&p))
                            .unwrap_or_else(|| "every snapshot".into())
                    ),
                    Tone::Good,
                ));
            }
            Err(e) => self.notice = Some((e, Tone::Bad)),
        }
    }

    // ---- delete a job (never its repository)

    pub fn delete_blocker(&self) -> Option<String> {
        if self.delete_busy {
            return Some("Deleting…".into());
        }
        let j = self.selected()?;
        if j.health == "running" || self.busy() {
            return Some("Wait for the job's work to end".into());
        }
        None
    }

    /// The question before a delete: (job, repository).
    pub fn delete_question(&self) -> Option<(String, String)> {
        if self.delete_blocker().is_some() {
            return None;
        }
        let j = self.selected()?;
        Some((j.name.clone(), j.repo.clone()))
    }

    pub fn start_delete(&mut self) -> Option<String> {
        let (name, _) = self.delete_question()?;
        self.delete_busy = true;
        Some(name)
    }

    pub fn deleted(&mut self, r: Result<Deleted, String>) {
        self.delete_busy = false;
        match r {
            Ok(d) => {
                self.jobs.retain(|j| j.name != d.job);
                if self.editing.as_deref() == Some(d.job.as_str()) {
                    self.open_new(false);
                }
                self.current = self.current.min(self.jobs.len().saturating_sub(1));
                self.job_changed();
                self.notice = Some((d.verdict(), Tone::Good));
            }
            Err(e) => self.notice = Some((e, Tone::Bad)),
        }
    }

    // ---- rows and words

    /// One job row: title, subtitle, meta, tone, badge.
    pub fn job_row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let j = self.jobs.get(i)?;
        let (badge, tone) = health_badge(j.health);
        let meta = if j.schedule_on {
            format!("⏲ {}", j.schedule)
        } else {
            "manual".into()
        };
        Some((j.name.clone(), j.message.clone(), meta, tone, badge.into()))
    }

    /// One snapshot row.
    pub fn snap_row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let s = self.snaps.get(i)?;
        let (tone, badge) = if s.complete {
            (Tone::Good, "COMPLETE")
        } else {
            (Tone::Warn, "INCOMPLETE")
        };
        let mut sub = format!("{} files · {}", s.files, human_bytes(s.bytes));
        if s.bytes_new > 0 {
            sub.push_str(&format!(" · {} new", human_bytes(s.bytes_new)));
        }
        if s.errors_total > 0 {
            sub.push_str(&format!(" · {} not readable", s.errors_total));
        }
        Some((
            s.time_local.clone(),
            sub,
            s.short_id.clone(),
            tone,
            badge.into(),
        ))
    }

    /// The retention decisions shown: the current dry run, else the last
    /// prune of this job.
    pub fn decisions(&self) -> &[fb::Decision] {
        if let Some(p) = self.current_plan() {
            return &p.decisions;
        }
        match &self.outcome {
            Some(Outcome::Pruned(p)) => &p.decisions,
            _ => &[],
        }
    }

    pub fn decision_row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let d = self.decisions().get(i)?;
        let (tone, badge) = if d.keep {
            (Tone::Good, "KEEP")
        } else {
            (Tone::Warn, "REMOVE")
        };
        let why = if d.reasons.is_empty() {
            "no rule keeps it".to_owned()
        } else {
            format!("kept as {}", d.reasons.join(", "))
        };
        Some((
            d.time_local.clone(),
            why,
            d.short_id.clone(),
            tone,
            badge.into(),
        ))
    }

    /// The rows of the last result: files not read, restored with damage,
    /// problems found by a check.
    pub fn result_rows(&self) -> Vec<(String, String, String, Tone, String)> {
        match &self.outcome {
            Some(Outcome::Ran(r)) => r
                .unread
                .iter()
                .map(|l| {
                    let (p, e) = l.split_once(": ").unwrap_or((l, ""));
                    (
                        p.to_owned(),
                        e.to_owned(),
                        String::new(),
                        Tone::Warn,
                        "NOT READ".into(),
                    )
                })
                .collect(),
            Some(Outcome::Restored(r)) => r
                .damaged
                .iter()
                .map(|(p, why, b)| {
                    (
                        p.clone(),
                        format!("{why}; {} filled with zeros", human_bytes(*b)),
                        String::new(),
                        Tone::Warn,
                        "DAMAGED".into(),
                    )
                })
                .collect(),
            Some(Outcome::Checked(v)) => v
                .problems
                .iter()
                .map(|(what, obj, detail, fixed)| {
                    let (t, b) = if *fixed {
                        (Tone::Good, "REPAIRED")
                    } else {
                        (Tone::Bad, "PROBLEM")
                    };
                    (
                        format!("{what} {obj}"),
                        detail.clone(),
                        String::new(),
                        t,
                        b.into(),
                    )
                })
                .chain(v.affected.iter().map(|(s, p)| {
                    (
                        p.clone(),
                        format!("cannot be restored completely from snapshot {s}"),
                        String::new(),
                        Tone::Warn,
                        "AFFECTED".into(),
                    )
                }))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The selected job's details: (label, value, tone).
    pub fn details(&self) -> Vec<(String, String, Tone)> {
        let Some(j) = self.selected() else {
            return Vec::new();
        };
        let (_, tone) = health_badge(j.health);
        let mut v = vec![
            ("Health".into(), j.message.clone(), tone),
            ("Repository".into(), j.repo.clone(), Tone::Neutral),
            ("Backs up".into(), j.sources.join("\n"), Tone::Neutral),
            (
                "Last run".into(),
                match (&j.last_run, &j.last_result) {
                    (Some(t), Some(r)) => format!("{t} ({r})"),
                    (Some(t), None) => t.clone(),
                    _ => "never".into(),
                },
                Tone::Neutral,
            ),
            (
                "Next run".into(),
                match (&j.next_run, j.schedule_on) {
                    (Some(t), true) => format!("{t} ({})", j.schedule),
                    (None, true) => j.schedule.clone(),
                    _ => "only when started here (no schedule)".into(),
                },
                Tone::Neutral,
            ),
        ];
        if j.bytes > 0 || j.files > 0 {
            v.push((
                "Last snapshot".into(),
                format!("{} files, {}", j.files, human_bytes(j.bytes)),
                Tone::Neutral,
            ));
        }
        v.push((
            "Keeps".into(),
            j.keep
                .filter(|p| !p.is_empty())
                .map(|p| fb::policy_words(&p))
                .unwrap_or_else(|| "every snapshot (no retention set)".into()),
            Tone::Neutral,
        ));
        v
    }

    pub fn schedule_text(&self) -> String {
        if let Some(e) = &self.schedule_error {
            return e.clone();
        }
        match self.selected() {
            Some(j) if j.schedule_on => format!(
                "A systemd user timer runs this job ({}) even when the app is closed",
                j.schedule
            ),
            Some(_) => {
                "Off: the job runs only when started here or with `drivesalvage backup job run`"
                    .into()
            }
            None => String::new(),
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => ("Stopping cleanly…".into(), Tone::Warn),
            Phase::Failed => (
                self.error.clone().unwrap_or_else(|| "The job failed".into()),
                Tone::Bad,
            ),
            Phase::Stopped if self.outcome.is_none() => (
                "Stopped. Nothing was changed; a stopped backup reuses what it stored on the next run."
                    .into(),
                Tone::Unknown,
            ),
            Phase::Done | Phase::Problems | Phase::Stopped => {
                let v = match &self.outcome {
                    Some(Outcome::Ran(r)) => r.verdict.clone(),
                    Some(Outcome::Restored(r)) => r.verdict(),
                    Some(Outcome::Checked(v)) => v.verdict(),
                    Some(Outcome::Pruned(p)) => p.verdict(),
                    None => String::new(),
                };
                let t = match self.phase {
                    Phase::Done => Tone::Good,
                    Phase::Problems => Tone::Warn,
                    _ => Tone::Unknown,
                };
                (v, t)
            }
            Phase::Idle => match self.selected() {
                None if !self.loaded => ("Reading the backup jobs…".into(), Tone::Neutral),
                None => (
                    "No backup jobs yet. Save one with New job (or `drivesalvage backup job add`)."
                        .into(),
                    Tone::Neutral,
                ),
                Some(j) => (
                    format!("Ready: Run now backs up '{}' into {}.", j.name, j.repo),
                    Tone::Neutral,
                ),
            },
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        match self.phase {
            Phase::Idle => ("READY", Tone::Neutral),
            Phase::Working => (
                match self.op {
                    Some(Op::Run) => "BACKING UP",
                    Some(Op::Restore) => "RESTORING",
                    Some(Op::Check) => "CHECKING",
                    Some(Op::DryRun) => "DRY RUN",
                    _ => "PRUNING",
                },
                Tone::Accent,
            ),
            Phase::Stopping => ("STOPPING", Tone::Warn),
            Phase::Done => ("DONE", Tone::Good),
            Phase::Problems => ("PROBLEMS", Tone::Warn),
            Phase::Stopped => ("STOPPED", Tone::Unknown),
            Phase::Failed => ("FAILED", Tone::Bad),
        }
    }

    /// What the job panel's title notes: the job of the running work.
    pub fn op_title(&self) -> &'static str {
        match self.op {
            Some(Op::Run) | None => "RUN",
            Some(Op::Restore) => "RESTORE",
            Some(Op::Check) => "CHECK",
            Some(Op::DryRun) | Some(Op::Prune) => "RETENTION",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, health: &'static str) -> JobRow {
        JobRow {
            name: name.into(),
            repo: "/media/b/repo".into(),
            sources: vec!["/home/u/Photos".into()],
            schedule: "manual".into(),
            schedule_on: false,
            last_run: None,
            last_result: None,
            next_run: None,
            health,
            message: "not run yet".into(),
            files: 0,
            bytes: 0,
            schedule_installed: false,
            keep: None,
            exclude: Vec::new(),
        }
    }

    fn entry(path: &str, dir: bool) -> SnapEntry {
        SnapEntry {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            dir,
            kind: if dir { "dir" } else { "file" },
            size: 5,
            mtime: "2026-12-20T10:00:00Z".into(),
            unreadable_bytes: 0,
            error: None,
        }
    }

    fn snap(id: &str, complete: bool) -> SnapshotRow {
        SnapshotRow {
            id: format!("{id}00000000"),
            short_id: id.into(),
            time_local: "2026-12-20 10:00".into(),
            job: Some("photos".into()),
            paths: vec!["/home/u/Photos".into()],
            complete,
            errors_total: u64::from(!complete),
            files: 10,
            bytes: 1000,
            bytes_new: 10,
        }
    }

    #[test]
    fn jobs_snapshots_and_restore() {
        let mut f = Fbackup::default();
        assert!(f.blocker(Op::Run).unwrap().contains("Reading"));
        f.set_jobs(Vec::new());
        assert!(f.headline().0.contains("No backup jobs"));
        f.set_jobs(vec![job("docs", "failed"), job("photos", "ok")]);
        assert_eq!(f.job_row(0).unwrap().4, "FAILED");
        assert_eq!(f.policy, default_policy());
        f.select(1);
        let (repo, name) = f.want_snapshots().unwrap();
        assert_eq!(
            (repo.to_str().unwrap(), name.as_str()),
            ("/media/b/repo", "photos")
        );
        assert!(f.want_snapshots().is_none());
        assert!(f.blocker(Op::Restore).unwrap().contains("Reading"));
        f.set_snapshots(
            "photos",
            Ok((vec![snap("abcd", true), snap("0123", false)], vec![])),
        );
        assert_eq!(f.snap_row(1).unwrap().4, "INCOMPLETE");
        assert!(f.blocker(Op::Restore).unwrap().contains("folder"));
        f.set_target("/out".into(), Some("/out is not empty".into()));
        assert!(f.start(Op::Restore).is_none());
        f.set_target("/new".into(), None);
        f.select_snapshot(1);
        let r = f.start(Op::Restore).unwrap();
        assert_eq!(
            r,
            Request::Restore {
                repo: "/media/b/repo".into(),
                snapshot: "012300000000".into(),
                paths: vec![],
                target: "/new".into()
            }
        );
        assert!(f.start(Op::Run).is_none(), "one job at a time");
        f.event(JobEvent::Fraction(Some(0.5), "3 files".into()));
        assert_eq!(f.headline().0, "3 files");
        assert_eq!(f.word().0, "RESTORING");
        let reload = f.finish(Ok(Outcome::Restored(Restored {
            target: "/new".into(),
            files: 10,
            files_intact: 9,
            damaged: vec![("a.jpg".into(), "damaged".into(), 4096)],
            ..Restored::default()
        })));
        assert!(!reload);
        assert_eq!(f.phase, Phase::Problems);
        assert_eq!(f.result_rows()[0].4, "DAMAGED");
        assert!(f.target.is_none(), "the next restore needs a new folder");
        // Another job: its own snapshots and policy.
        f.select(0);
        assert!(f.snaps.is_empty());
        assert_eq!(f.want_snapshots().unwrap().1, "docs");
    }

    #[test]
    fn prune_needs_a_current_dry_run() {
        let mut f = Fbackup::default();
        let mut j = job("photos", "ok");
        j.keep = Some(Policy {
            last: 3,
            ..Policy::default()
        });
        f.set_jobs(vec![j]);
        assert_eq!(f.keep(0), 3);
        assert!(f.blocker(Op::Prune).unwrap().contains("dry run"));
        let Some(Request::Prune { dry_run: true, .. }) = f.start(Op::DryRun) else {
            panic!("no dry run");
        };
        let plan = Pruned {
            dry_run: true,
            decisions: vec![fb::Decision {
                short_id: "abcd".into(),
                time_local: "t".into(),
                keep: false,
                reasons: vec![],
            }],
            kept: 3,
            removed: 1,
            ..Pruned::default()
        };
        f.finish(Ok(Outcome::Pruned(plan)));
        assert_eq!(f.decision_row(0).unwrap().4, "REMOVE");
        assert!(f.blocker(Op::Prune).is_none());
        // Changing a rule needs a new dry run.
        f.set_keep(0, 4);
        assert!(f.blocker(Op::Prune).is_some());
        f.set_keep(0, 3);
        let Some(Request::Prune { dry_run: false, .. }) = f.start(Op::Prune) else {
            panic!("no prune");
        };
        f.finish(Ok(Outcome::Pruned(Pruned {
            kept: 3,
            removed: 1,
            ..Pruned::default()
        })));
        assert!(f.plan.is_none());
        assert!(f.headline().0.contains("removed 1"));
        for i in 0..5 {
            f.set_keep(i, 0);
        }
        assert!(f.blocker(Op::DryRun).unwrap().contains("at least one"));
    }

    #[test]
    fn run_stop_schedule_and_new_job() {
        let mut f = Fbackup::default();
        f.set_jobs(vec![job("photos", "never")]);
        assert_eq!(
            f.start(Op::Run),
            Some(Request::Run {
                job: "photos".into()
            })
        );
        assert!(f.stop());
        assert!(!f.stop());
        assert!(f.finish(Err("stopped".into())));
        assert_eq!(f.phase, Phase::Stopped);
        f.start(Op::Run).unwrap();
        f.finish(Ok(Outcome::Ran(Ran {
            job: "photos".into(),
            result: "failed".into(),
            verdict: "Backup 'photos' failed: not there".into(),
            snapshot: None,
            files: 0,
            bytes: 0,
            bytes_new: 0,
            unread: vec![],
            unread_total: 0,
        })));
        assert_eq!(f.word().0, "FAILED");
        assert!(f.headline().0.contains("not there"));
        // Schedule.
        assert!(f.start_schedule(false).is_none(), "already off");
        assert_eq!(f.start_schedule(true), Some(("photos".into(), true)));
        assert!(f.start_schedule(true).is_none(), "busy");
        let mut on = job("photos", "never");
        on.schedule_on = true;
        on.schedule = "daily".into();
        f.schedule_done("photos", Ok(Some(on)));
        assert!(f.selected().unwrap().schedule_on);
        assert!(f.schedule_text().contains("timer"));
        f.start_schedule(false).unwrap();
        f.schedule_done("photos", Err("no systemd".into()));
        assert_eq!(f.schedule_text(), "no systemd");
        // A new job.
        f.open_new(true);
        assert!(f.new_blocker().unwrap().contains("name"));
        f.set_new_name("photos");
        assert!(f.new_blocker().unwrap().contains("already"));
        f.set_new_name("docs");
        f.set_new_repo("/media/b/repo2".into());
        f.add_new_paths(vec!["/home/u/Docs".into(), "/home/u/Docs".into()]);
        assert_eq!(f.new.paths.len(), 1);
        let Some(Save::New(n)) = f.start_add() else {
            panic!("a new job");
        };
        assert_eq!(n.name, "docs");
        f.added(Ok(job("docs", "never")));
        assert!(!f.new_open);
        assert_eq!(f.selected().unwrap().name, "docs");
    }

    #[test]
    fn browse_and_restore_one_item() {
        let mut f = Fbackup::default();
        f.set_jobs(vec![job("photos", "ok")]);
        f.want_snapshots();
        f.set_snapshots("photos", Ok((vec![snap("abcd", true)], vec![])));
        assert_eq!(f.restore_what(), "the whole snapshot");
        let (repo, id, path) = f.open_browser().unwrap();
        assert_eq!(
            (repo.to_str().unwrap(), path.as_str()),
            ("/media/b/repo", "")
        );
        assert!(f.open_browser().is_some(), "reopens at the top");
        f.set_listing(&id, "", Ok(vec![entry("Photos", true)]));
        assert!(f.up().is_none(), "the top has no parent");
        let (_, _, p) = f.enter(0).unwrap();
        assert_eq!(p, "Photos");
        assert!(f.enter(0).is_none(), "one listing at a time");
        f.set_listing(
            &id,
            "Photos",
            Ok(vec![
                entry("Photos/2024", true),
                entry("Photos/a.jpg", false),
            ]),
        );
        assert!(f.enter(1).is_none(), "a file is not opened");
        assert_eq!(f.restore_what(), "'Photos'");
        f.select_entry(1);
        assert_eq!(f.restore_what(), "'Photos/a.jpg'");
        assert_eq!(f.entry_row(0).unwrap().4, "FOLDER");
        f.set_target("/new".into(), None);
        let Some(Request::Restore { paths, .. }) = f.start(Op::Restore) else {
            panic!("no restore");
        };
        assert_eq!(paths, vec!["Photos/a.jpg".to_owned()]);
        f.finish(Err("x".into()));
        assert_eq!(f.up().unwrap().2, "");
        assert_eq!(parent_path("a/b/c"), "a/b");
        // Another snapshot closes the browser.
        f.snaps.push(snap("ef01", true));
        f.select_snapshot(1);
        assert!(f.browser.is_none());
    }

    #[test]
    fn edit_keep_and_delete() {
        let mut f = Fbackup::default();
        let mut j = job("photos", "ok");
        j.exclude = vec!["*.tmp".into()];
        f.set_jobs(vec![j, job("music", "ok")]);
        assert!(f.open_edit());
        assert_eq!(f.editing.as_deref(), Some("photos"));
        assert_eq!(f.new_exclude, "*.tmp");
        // The name of the job edited is not "already there".
        assert!(f.new_blocker().is_none(), "{:?}", f.new_blocker());
        f.set_new_exclude("*.tmp, cache/");
        f.add_new_paths(vec!["/home/u/More".into()]);
        f.remove_new_path(0);
        let Some(Save::Edit(form)) = f.start_add() else {
            panic!("no edit");
        };
        assert_eq!(form.name, "photos");
        assert_eq!(form.paths, vec![PathBuf::from("/home/u/More")]);
        assert_eq!(form.exclude, ["*.tmp", "cache/"]);
        let mut row = job("photos", "ok");
        row.repo = "/other".into();
        f.added(Ok(row));
        assert!(f.editing.is_none() && !f.new_open);
        assert!(f.notice.take().unwrap().0.contains("saved"));
        // Keep rules: the defaults differ from "none stored".
        assert!(f.keep_changed());
        let (job, p) = f.start_save_keep().unwrap();
        assert_eq!((job.as_str(), p), ("photos", Some(default_policy())));
        assert!(f.start_save_keep().is_none(), "busy");
        let mut row = job_row_with_keep("photos", default_policy());
        row.repo = "/other".into();
        f.keep_saved("photos", Ok(row));
        assert!(!f.keep_changed());
        assert!(f.keep_blocker().unwrap().contains("already"));
        assert!(f.notice.take().unwrap().0.contains("7 daily"));
        // Delete: the repository is named and kept.
        let (name, repo) = f.delete_question().unwrap();
        assert_eq!((name.as_str(), repo.as_str()), ("photos", "/other"));
        assert_eq!(f.start_delete().unwrap(), "photos");
        f.deleted(Ok(Deleted {
            job: "photos".into(),
            repo: "/other".into(),
            timer_removed: false,
        }));
        assert_eq!(f.jobs.len(), 1);
        assert_eq!(f.selected().unwrap().name, "music");
        assert!(f.notice.unwrap().0.contains("are kept"));
    }

    fn job_row_with_keep(name: &str, p: Policy) -> JobRow {
        let mut j = job(name, "ok");
        j.keep = Some(p);
        j
    }
}
